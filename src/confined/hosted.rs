//! A hosted model for a confined session: who holds the key, what it costs, when it ends.
//!
//! The session never gets the provider's key or address. It gets the relay's port and a password
//! that is good for this session only. The relay adds the key, sets the model, and counts.
//!
//! ```toml
//! [confined]
//! provider = "mistral"        # a [[provider]] with a token_file
//! input_per_mtok = 0.15       # what it charges per million tokens
//! output_per_mtok = 0.60
//! max_cost = 1.00             # per session
//! max_month = 15.00           # for all confined sessions of a month
//! ```
//!
//! The key is read from a file into this process. It is never put in an environment, an
//! argument, a log or an error, so a provider that takes it from a variable is refused.
//!
//! Before a request goes out, the most it can cost is taken from both limits, and its answer is
//! cut to what is left. So requests side by side cannot pass a limit together. The provider's own
//! count replaces that amount when the answer is complete; without a count the amount stays, so an
//! answer that broke off counts high. Only a request that never reached the provider, or that it
//! refused over the key, the credit or the rate, costs nothing.
//!
//! The month is a file that every session adds to under a lock: a line when an amount is taken,
//! and one that gives back what was not used. After a crash the second line is missing. The
//! amount then stays spent, as the provider may have charged it, until the month is over.

use std::fs::{File, TryLockError};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};

use crate::config::Config;
use crate::provider::{self, Caps};
use crate::worker::meter::{Counted, Price, most_input, usage_of};
use crate::worker::shape::MAX_OUTPUT_TOKENS;

/// `[confined]` in the config file. Without a provider, a session uses the server in `[server]`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConfinedConfig {
    /// The `[[provider]]` that answers, with its model.
    pub provider: String,
    pub currency: String,
    /// The provider's price per million tokens, in `currency`.
    pub input_per_mtok: f64,
    pub output_per_mtok: f64,
    /// The most one session may cost.
    pub max_cost: f64,
    /// The most all confined sessions on this machine may cost in one month.
    pub max_month: f64,
    /// The conversation's size, in tokens, that the text interface plans with. It sums up the
    /// older part before that.
    pub context_tokens: u64,
}

impl Default for ConfinedConfig {
    fn default() -> Self {
        Self {
            provider: String::new(),
            currency: "EUR".into(),
            input_per_mtok: 0.0,
            output_per_mtok: 0.0,
            max_cost: 1.0,
            max_month: 15.0,
            context_tokens: 100_000,
        }
    }
}

impl ConfinedConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// An answer shorter than this is not worth a request.
const LEAST_OUTPUT: u64 = 256;

/// The provider behind the relay, for one session. No `Debug`: it holds the key.
pub struct Hosted {
    pub name: String,
    pub host: String,
    pub model: String,
    /// What the session must show the relay.
    pub password: String,
    pub url: String,
    pub key: String,
    /// Where the key came from; the profile denies it.
    pub key_file: PathBuf,
    pub context_tokens: u64,
    /// The session's clone, to say where its work is.
    pub work: PathBuf,
    caps: Caps,
    currency: String,
    price: Price,
    /// In millionths of the currency, like every amount here.
    limit: u64,
    month_limit: u64,
    purse: Mutex<Purse>,
    /// The folder of the months' files.
    ledger: PathBuf,
}

#[derive(Default)]
struct Purse {
    spent: u64,
    /// Taken for requests that are still running.
    held: u64,
    /// The limit that ended the session, in words.
    reached: Option<String>,
    last: Option<Counted>,
}

/// The provider `[confined]` names, ready to use; `None` without one. `state` holds the ledger.
pub fn open(cfg: &Config, home: &Path, state: &Path) -> Result<Option<Hosted>> {
    let c = &cfg.confined;
    if c.provider.is_empty() {
        return Ok(None);
    }
    let mut p = provider::find(&cfg.providers, &c.provider)?.clone();
    if !p.token_env.is_empty() || p.token_file.trim().is_empty() {
        bail!(
            "provider {}: a confined session needs token_file, and no token_env",
            p.name
        );
    }
    if let Some(rest) = p.token_file.strip_prefix("~/") {
        p.token_file = home.join(rest).display().to_string();
    }
    let host = host(&p.name, &p.url)?;
    if p.model.trim().is_empty() {
        bail!("provider {}: no model", p.name);
    }
    let good = |v: f64| v.is_finite() && v > 0.0;
    if !good(c.input_per_mtok)
        || !good(c.output_per_mtok)
        || !good(c.max_cost)
        || !good(c.max_month)
    {
        bail!(
            "[confined] needs input_per_mtok, output_per_mtok, max_cost and max_month above zero"
        );
    }
    // The ledger is read by words.
    if c.currency.is_empty() || !c.currency.chars().all(|c| c.is_ascii_alphabetic()) {
        bail!("[confined] currency must be a word such as EUR");
    }
    let key = p.token()?;
    let key_file = private(&p.name, p.token_path())?;
    Ok(Some(Hosted {
        password: password()?,
        url: p.chat_url()?,
        caps: p.caps(),
        name: p.name,
        host,
        model: p.model,
        key,
        key_file,
        context_tokens: c.context_tokens,
        work: PathBuf::new(),
        currency: c.currency.clone(),
        price: Price {
            input_per_mtok: c.input_per_mtok,
            output_per_mtok: c.output_per_mtok,
        },
        limit: (c.max_cost * 1e6).floor() as u64,
        month_limit: (c.max_month * 1e6).floor() as u64,
        purse: Mutex::default(),
        ledger: state.to_path_buf(),
    }))
}

/// The provider's host. The key goes there, so only over https; plain http within this machine.
fn host(name: &str, url: &str) -> Result<String> {
    let u = reqwest::Url::parse(url.trim()).with_context(|| format!("provider {name}: url"))?;
    let host = u.host_str().unwrap_or_default().to_string();
    let here = ["127.0.0.1", "localhost", "[::1]"].contains(&host.as_str());
    if u.scheme() != "https" && !(here && u.scheme() == "http") {
        bail!("provider {name}: url must start with https://");
    }
    if !u.username().is_empty() || u.password().is_some() || u.query().is_some() {
        bail!("provider {name}: url must be an address only");
    }
    Ok(host)
}

/// The key's file, resolved. Another user of this machine must not be able to read it. Errors
/// name neither the path nor the content.
fn private(name: &str, file: Option<PathBuf>) -> Result<PathBuf> {
    let file = file.and_then(|f| f.canonicalize().ok());
    let file = file.with_context(|| format!("provider {name}: cannot find token_file"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = file.metadata();
        let mode = meta.map_or(0o777, |m| m.permissions().mode());
        if mode & 0o077 != 0 {
            bail!("provider {name}: others can read token_file; make it chmod 600");
        }
    }
    Ok(file)
}

fn password() -> Result<String> {
    let mut b = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(b.iter().map(|b| format!("{b:02x}")).collect())
}

/// `YYYY-MM`, in UTC.
fn month() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let ms = now.unwrap_or_default().as_millis() as u64;
    crate::session::format_utc_ms(ms)[..7].to_string()
}

/// Whether one key was pressed for yes. Anything else is a no.
pub fn yes(input: &mut impl Read) -> Result<bool> {
    let mut key = [0u8; 1];
    Ok(input.read(&mut key)? == 1 && key[0].eq_ignore_ascii_case(&b'y'))
}

/// One month's file, locked against other sessions until this is dropped.
struct Month {
    file: File,
    path: PathBuf,
}

/// How long another session may hold the file. It needs a moment only, unless it was stopped.
const LOCK_WAIT: Duration = Duration::from_secs(2);

impl Month {
    fn lock(path: PathBuf) -> std::io::Result<Self> {
        let file = File::options()
            .read(true)
            .append(true)
            .create(true)
            .open(&path)?;
        let end = Instant::now() + LOCK_WAIT;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { file, path }),
                Err(TryLockError::Error(e)) => return Err(e),
                Err(TryLockError::WouldBlock) if Instant::now() > end => {
                    return Err(std::io::Error::other("another process holds its file"));
                }
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    /// The sum of the lines in `currency`. A line that cannot be read is an error: a limit must
    /// not rest on half a count.
    fn sum(&mut self, currency: &str) -> Result<u64> {
        let mut text = String::new();
        self.file.rewind()?;
        self.file.read_to_string(&mut text)?;
        if !text.is_empty() && !text.ends_with('\n') {
            bail!("the last line in {} is cut off", self.path.display());
        }
        let mut sum = 0i64;
        for line in text.lines() {
            let amount = line.split_once(' ').map(|(c, n)| (c, n.parse::<i64>()));
            let Some((c, Ok(n))) = amount else {
                bail!("a line in {} is no amount", self.path.display());
            };
            if c == currency {
                sum = sum.saturating_add(n);
            }
        }
        Ok(sum.max(0) as u64)
    }

    fn add(&mut self, currency: &str, micro: i64) -> std::io::Result<()> {
        let before = self.file.metadata()?.len();
        let line = format!("{currency} {micro}\n");
        // On the disk before the request goes out.
        let done = self.file.write_all(line.as_bytes());
        let done = done.and_then(|()| self.file.sync_data());
        if done.is_err() {
            // Half a line would stop every later count.
            let _ = self.file.set_len(before);
        }
        done
    }
}

impl Hosted {
    pub fn label(&self) -> String {
        format!("{} at {}", self.model, self.host)
    }

    fn money(&self, micro: u64) -> String {
        // Up to the next cent: a shown amount is never less than what was counted.
        let cents = micro.div_ceil(10_000);
        format!("{} {}.{:02}", self.currency, cents / 100, cents % 100)
    }

    pub fn limit(&self) -> String {
        self.money(self.limit)
    }

    /// What is asked before every session of the project at `source`.
    pub fn question(&self, source: &Path) -> Result<String> {
        let left = self.month_limit.saturating_sub(self.month_total()?);
        if left == 0 {
            bail!(
                "this month's limit of {} for confined sessions is reached",
                self.money(self.month_limit)
            );
        }
        // Down to the cent: not more than there is.
        let left = self.money(left / 10_000 * 10_000);
        Ok(format!(
            "What the agent reads in {} goes to {} ({}).\n\
             This session costs at most {}. Left this month: {left} of {}.\n\
             Start? [y/N] ",
            source.display(),
            self.name,
            self.host,
            self.limit(),
            self.money(self.month_limit),
        ))
    }

    fn purse(&self) -> MutexGuard<'_, Purse> {
        self.purse.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn cost(&self, input: u64, output: u64) -> u64 {
        let micro =
            input as f64 * self.price.input_per_mtok + output as f64 * self.price.output_per_mtok;
        micro.ceil() as u64
    }

    /// `obj` with the hosted model and only the fields the provider knows.
    fn shaped(&self, mut obj: Map<String, Value>) -> Map<String, Value> {
        obj.insert("model".into(), self.model.clone().into());
        if !self.caps.top_k {
            obj.remove("top_k");
        }
        if !self.caps.reasoning_effort {
            obj.remove("reasoning_effort");
        }
        obj.remove("stream_options");
        if obj.get("stream").and_then(Value::as_bool) == Some(true) && self.caps.stream_usage {
            let opts = serde_json::json!({ "include_usage": true });
            obj.insert("stream_options".into(), opts);
        }
        obj
    }

    /// Make `obj` the request to send, and take the most it can cost from both limits.
    pub fn take(self: &Arc<Self>, obj: Map<String, Value>) -> Result<Held, String> {
        let mut obj = self.shaped(obj);
        // None to a provider may mean no limit.
        let asked = obj.get("max_tokens").and_then(Value::as_u64);
        let asked = asked.filter(|n| *n > 0);
        // Measured with the longest limit it can get.
        obj.insert("max_tokens".into(), MAX_OUTPUT_TOKENS.into());
        let mut body = Value::Object(obj);

        let stop = |e: &dyn std::fmt::Display| format!("the month's cost cannot be counted: {e}");
        let mut purse = self.purse();
        let mut month = Month::lock(self.file()).map_err(|e| stop(&e))?;
        let this_month = month.sum(&self.currency).map_err(|e| stop(&e))?;
        let input = most_input(&body, purse.last.as_ref());
        let of_session = self
            .limit
            .saturating_sub(purse.spent.saturating_add(purse.held));
        let of_month = self.month_limit.saturating_sub(this_month);
        let left = of_session.min(of_month);
        let for_output = left.saturating_sub(self.cost(input, 0));
        let room = (for_output as f64 / self.price.output_per_mtok).floor() as u64;
        if room < LEAST_OUTPUT {
            let limit = if of_session <= of_month {
                format!("this session's limit of {}", self.limit())
            } else {
                format!("this month's limit of {}", self.money(self.month_limit))
            };
            let why = format!(
                "what is left of {limit} does not pay for another request. The work is in {}; \
                 ctrl+q ends the session and commits it",
                self.work.display()
            );
            purse.reached = Some(limit);
            return Err(why);
        }
        let output = asked.unwrap_or(MAX_OUTPUT_TOKENS);
        let output = output.min(MAX_OUTPUT_TOKENS).min(room);
        let micro = self.cost(input, output);
        month
            .add(&self.currency, micro as i64)
            .map_err(|e| stop(&e))?;
        purse.held += micro;
        body["max_tokens"] = output.into();
        Ok(Held {
            of: self.clone(),
            month: month.path.clone(),
            micro,
            body,
            answer: Vec::new(),
            sent: 0,
            complete: false,
        })
    }

    /// `text` without the key, should the provider repeat it.
    pub fn clean(&self, text: &str) -> String {
        text.replace(&self.key, "[key]")
    }

    fn file(&self) -> PathBuf {
        self.ledger.join(format!("cost-{}.txt", month()))
    }

    /// What this month's sessions on this machine cost, as far as re counted it, with the amounts
    /// taken for requests that still run.
    fn month_total(&self) -> Result<u64> {
        Month::lock(self.file())?.sum(&self.currency)
    }

    /// What the user reads at the end.
    pub fn bill(&self) -> String {
        let (cost, reached) = {
            let p = self.purse();
            (p.spent.saturating_add(p.held), p.reached.clone())
        };
        let reached = reached.map_or(String::new(), |limit| {
            format!("re refused at least one request because of {limit}.\n")
        });
        let month = match self.month_total() {
            Ok(m) => format!(
                "about {} of at most {}",
                self.money(m),
                self.money(self.month_limit)
            ),
            Err(e) => format!("not known, {e:#}"),
        };
        format!(
            "{reached}This session cost about {} of at most {}. This month's confined sessions on \
             this Mac: {month}.\n\
             Other use of the same key is not in that figure; {} has the exact one.",
            self.money(cost),
            self.limit(),
            self.name,
        )
    }
}

/// The amount taken for one request. Dropping it settles the account, however the request ended.
pub struct Held {
    of: Arc<Hosted>,
    /// The file the amount was taken in; the month may have changed since.
    month: PathBuf,
    micro: u64,
    pub body: Value,
    answer: Vec<u8>,
    /// How much of the answer the session has.
    sent: usize,
    complete: bool,
}

impl Held {
    /// Take a part of the answer; gives the lines it completes, without the key. Whole lines, since
    /// the key could arrive in two parts.
    pub fn read(&mut self, part: &[u8]) -> Vec<u8> {
        self.answer.extend_from_slice(part);
        let new = &self.answer[self.sent..];
        let end = new.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        self.hand_on(end)
    }

    /// The answer ended as it should; gives what is left of it.
    pub fn complete(&mut self) -> Vec<u8> {
        self.complete = true;
        self.hand_on(self.answer.len() - self.sent)
    }

    fn hand_on(&mut self, len: usize) -> Vec<u8> {
        let new = &self.answer[self.sent..self.sent + len];
        let text = self.of.clean(&String::from_utf8_lossy(new));
        self.sent += len;
        text.into_bytes()
    }

    /// The provider did no work for this request.
    pub fn free(mut self) {
        self.give_back(0);
        self.micro = 0;
    }

    /// The provider's count; from a whole answer only, since an early one may be too low.
    fn usage(&self) -> Option<(u64, u64)> {
        let text = String::from_utf8_lossy(&self.answer);
        let whole = self.complete || text.trim_end().ends_with("data: [DONE]");
        // No request has an empty prompt: a zero is no count.
        usage_of(&text).filter(|(input, _)| whole && *input > 0)
    }

    /// Put `cost` in the place of the amount taken.
    fn give_back(&mut self, cost: u64) {
        let mut purse = self.of.purse();
        purse.held -= self.micro;
        purse.spent = purse.spent.saturating_add(cost);
        drop(purse);
        let back = i64::try_from(cost)
            .unwrap_or(i64::MAX)
            .saturating_sub(self.micro as i64);
        let month = Month::lock(self.month.clone());
        if let Err(e) = month.and_then(|mut m| m.add(&self.of.currency, back)) {
            tracing::warn!("the amount taken stays in the month's cost: {e}");
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if self.micro == 0 {
            return;
        }
        let usage = self.usage();
        let cost = usage.map_or(self.micro, |(i, o)| self.of.cost(i, o));
        self.give_back(cost);
        if let Some((input, _)) = usage {
            self.of.purse().last = Some(Counted::new(&self.body, input));
        }
    }
}

#[cfg(test)]
#[path = "hosted_tests.rs"]
mod tests;

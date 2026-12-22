//! `re eval PLAN.yaml`: run the corpus through the worker and score it against the fixes.
//!
//! ```yaml
//! cases: cases.yaml              # {repo, run_id, fix_pr}, relative to the plan
//! work_dir: /srv/eval-1          # absolute, new: one directory per case goes in it
//! zwinger: /usr/local/bin/zwinger
//! worker: {provider: mistral, model: mistral-small-latest}
//! judge: {provider: mistral, model: mistral-large-latest}
//! max_requests: 60               # for the whole run, workers and judge
//! max_tokens: 200000             # for the whole run; counted when max_cost is set
//! prices_file: prices.yaml       # with max_cost; see `crate::worker::meter`
//! max_cost: 0.50                 # for the whole run
//! github_token_env: GITHUB_TOKEN # the variable that holds a public-read token
//! saved: saved                   # optional: read the cases from here, see below
//! deny: [/srv/secrets]           # optional: more absolute paths no worker may read or write
//! ```
//!
//! With `saved`, `re eval PLAN.yaml --fetch` fills that directory first and asks no model; the
//! run then needs no GitHub token (`super::saved`).
//!
//! A provider that is not on this machine may cost money: the run then needs `max_cost` and
//! `--approved REF`, which names the approval and is kept in the report (REQ-EVAL-004). The price
//! table must price both models. A server on this machine that passes requests on to a paid
//! provider cannot be told apart from a free one.
//!
//! The first worker or judge that fails ends the run, and nothing is tried again. Only a whole
//! run has a score; a worker that used up its own steps or time counts as a disagreement
//! there. Under half agreement the worker is not used for this job; only a set of
//! `DECIDING_CASES` or more can retire it (REQ-EVAL-001).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::gate::without_quotes;
use super::judge::{Agreement, Judge, Verdict};
use super::saved::{self, Saved};
use crate::config::Config;
use crate::provider::{self, ProviderConfig};
use crate::worker::cli::{Task, denied};
use crate::worker::diagnose::{Diagnosis, Standing, diagnose_fetched};
use crate::worker::fetch::{self, LOG_HOSTS, Source};
use crate::worker::meter::{Meter, PriceTable};
use crate::worker::scrub::scrub;

/// The most bytes of logs one case may have.
const MAX_LOG_BYTES: usize = 20 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    pub repo: String,
    pub run_id: u64,
    pub fix_pr: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cases {
    cases: Vec<Case>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub cases: PathBuf,
    pub work_dir: PathBuf,
    pub zwinger: PathBuf,
    pub worker: Model,
    pub judge: Model,
    pub max_requests: u64,
    pub max_tokens: u64,
    #[serde(default)]
    pub prices_file: Option<PathBuf>,
    #[serde(default)]
    pub max_cost: Option<f64>,
    #[serde(default = "token_env")]
    pub github_token_env: String,
    #[serde(default)]
    pub saved: Option<PathBuf>,
    #[serde(default)]
    pub deny: Vec<PathBuf>,
}

fn token_env() -> String {
    "GITHUB_TOKEN".into()
}

/// One case that ran.
#[derive(Debug, Serialize)]
pub struct Scored {
    pub case: Case,
    pub diagnosis: Diagnosis,
    /// `None` when the worker gave no answer to judge; that counts as a disagreement.
    pub verdict: Option<Verdict>,
}

/// The fewest cases that can retire or adopt the worker: the 95% margin is then about 18 points.
const DECIDING_CASES: usize = 30;

#[derive(Debug, Serialize, PartialEq)]
pub struct Score {
    pub agreed: usize,
    /// Of those, the diagnoses whose quoted evidence is in the log.
    pub agreed_supported: usize,
    pub total: usize,
    /// Under half agreement: the worker is not used for this job yet.
    pub under_half: bool,
    /// The set is large enough to retire or adopt the worker.
    pub decisive: bool,
    /// Under half agreement on a decisive set: the worker is retired for this job.
    pub retire: bool,
}

#[derive(Debug, Default, Serialize, PartialEq)]
pub struct Used {
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_micro: u64,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub worker: Model,
    pub judge: Model,
    pub approved: Option<String>,
    pub results: Vec<Scored>,
    pub used: Used,
    /// Why the run ended before its last case.
    pub stopped: Option<String>,
    /// Only for a whole run.
    pub score: Option<Score>,
}

/// A plan made ready: everything that can be refused without a request was checked.
pub struct Ready {
    plan: Plan,
    dir: PathBuf,
    cases: Vec<Case>,
    config: Config,
    source: Source,
    approved: Option<String>,
}

pub fn load(path: &Path, config: Config, approved: Option<String>) -> Result<Ready> {
    let approved = approved.filter(|a| !a.trim().is_empty());
    let ready = read_plan(path, config, approved)?;
    // Before a token is read, so that every provider's token file is checked the same way.
    denied(&ready.config.providers, &ready.plan.deny).context("the eval plan")?;
    for m in [&ready.plan.worker, &ready.plan.judge] {
        let p = provider::find(&ready.config.providers, &m.provider)?;
        let capped = ready.plan.max_cost.is_some() && ready.approved.is_some();
        if !is_local(&p.chat_url()?) && !capped {
            bail!(
                "provider {} is not on this machine: the eval needs max_cost and --approved",
                p.name
            );
        }
        // Whatever would stop the run later is refused before anything is paid.
        p.token()?;
        ready.meter(m, ready.plan.max_cost)?;
    }
    ready.usable()?;
    Ok(ready)
}

/// The plan and its cases, checked, but not yet whether its models may be asked.
fn read_plan(path: &Path, config: Config, approved: Option<String>) -> Result<Ready> {
    let read = |p: &Path| {
        std::fs::read_to_string(p).with_context(|| format!("cannot read {}", p.display()))
    };
    let plan: Plan = rivet_yaml::from_str(&read(path)?).context("the eval plan")?;
    let dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
    let cases: Cases =
        rivet_yaml::from_str(&read(&dir.join(&plan.cases))?).context("the eval cases")?;
    let mut seen = std::collections::HashSet::new();
    if cases.cases.is_empty() || !cases.cases.iter().all(|c| seen.insert(c.run_id)) {
        bail!("the eval cases: at least one, and each run once");
    }
    if !plan.work_dir.is_absolute() || !plan.zwinger.is_absolute() {
        bail!("the eval plan: work_dir and zwinger must be absolute paths");
    }
    provider::validate(&config.providers)?;
    let token = std::env::var(&plan.github_token_env).unwrap_or_default();
    let source = github(&cases.cases, token);
    Ok(Ready {
        plan,
        dir,
        cases: cases.cases,
        config,
        source,
        approved,
    })
}

/// GitHub, limited to the repositories of `cases`.
fn github(cases: &[Case], token: String) -> Source {
    Source {
        api: "https://api.github.com".into(),
        token,
        allow: cases.iter().map(|c| c.repo.clone()).collect(),
        log_hosts: LOG_HOSTS.iter().map(|h| h.to_string()).collect(),
        max_log_bytes: MAX_LOG_BYTES,
        timeout: Duration::from_secs(120),
    }
}

fn is_local(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    let host = url.host_str().unwrap_or("").trim_matches(['[', ']']);
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

impl Ready {
    /// Read GitHub at `api` and take logs from `log_host` instead (a test's stand-in).
    pub fn with_github(mut self, api: &str, log_host: &str) -> Self {
        self.source.api = api.into();
        self.source.log_hosts = vec![log_host.into()];
        self
    }

    /// Refuse a plan whose first worker could not start.
    fn usable(&self) -> Result<()> {
        self.task(&Used::default())?;
        let p = provider::find(&self.config.providers, &self.plan.worker.provider)?;
        if !p.tools || (self.plan.max_cost.is_some() && !p.stream_usage) {
            bail!(
                "provider {} needs tools, and stream_usage for max_cost",
                p.name
            );
        }
        if !self.plan.zwinger.is_file() {
            bail!(
                "the eval plan: no zwinger at {}",
                self.plan.zwinger.display()
            );
        }
        Ok(())
    }

    fn saved_dir(&self) -> Option<PathBuf> {
        Some(self.dir.join(self.plan.saved.as_ref()?))
    }

    /// Fetch every case into the plan's `saved` directory, which must be new. No model is asked.
    pub async fn fetch(&self) -> Result<Vec<PathBuf>> {
        let dir = self
            .saved_dir()
            .context("the eval plan: --fetch needs saved")?;
        std::fs::create_dir(&dir)
            .with_context(|| format!("saved {} must be new", dir.display()))?;
        let mut out = Vec::new();
        for case in &self.cases {
            let got = saved::fetch_case(&self.source, case)
                .await
                .with_context(|| format!("{} run {}", case.repo, case.run_id))?;
            out.push(saved::write(&dir, &got)?);
        }
        Ok(out)
    }

    /// Every saved case, checked, or `None` for each when the plan has no `saved`.
    fn saved_cases(&self) -> Result<Vec<Option<Saved>>> {
        let dir = self.saved_dir();
        let read = |case| dir.as_deref().map(|d| saved::read(d, case)).transpose();
        self.cases.iter().map(read).collect()
    }

    /// The case's logs and fix: `saved` if the repository is still public, else from GitHub.
    async fn inputs(&self, case: &Case, saved: Option<Saved>) -> Result<Saved> {
        let Some(saved) = saved else {
            return saved::fetch_case(&self.source, case).await;
        };
        fetch::require_public(&self.source, &case.repo).await?;
        Ok(saved)
    }

    /// Run every case in order, until one fails.
    pub async fn run(&self, re_bin: &Path) -> Result<Report> {
        let saved = self.saved_cases()?;
        std::fs::create_dir(&self.plan.work_dir).with_context(|| {
            format!(
                "work_dir {} must be new and its parent must exist",
                self.plan.work_dir.display()
            )
        })?;
        let mut report = Report {
            worker: self.plan.worker.clone(),
            judge: self.plan.judge.clone(),
            approved: self.approved.clone(),
            results: Vec::new(),
            used: Used::default(),
            stopped: None,
            score: None,
        };
        for (case, saved) in self.cases.iter().zip(saved) {
            if let Err(e) = self.one((case, saved), re_bin, &mut report).await {
                let why = scrub(&format!("{e:#}")).0;
                report.stopped = Some(format!("{} run {}: {why}", case.repo, case.run_id));
                return Ok(report);
            }
        }
        report.score = Some(score(&report.results));
        Ok(report)
    }

    async fn one(
        &self,
        (case, saved): (&Case, Option<Saved>),
        re_bin: &Path,
        report: &mut Report,
    ) -> Result<()> {
        let Saved { fix, run, .. } = self.inputs(case, saved).await?;
        let task = self.task(&report.used)?;
        let diagnosis = diagnose_fetched(
            &run,
            &self.config,
            re_bin.to_path_buf(),
            task,
            &self.plan.work_dir,
        )
        .await?;
        report.used.requests += diagnosis.requests;
        if let Some(c) = &diagnosis.cost {
            report
                .used
                .add(c.input_tokens, c.output_tokens, c.spent_micro);
        }
        let status = diagnosis.status;
        let why = diagnosis.error.clone().unwrap_or_default();
        // Without the quotes: they are log text, which anyone can write to sway the judge.
        let log: String = run
            .jobs
            .iter()
            .flat_map(|j| {
                let names = j.failing_steps.iter().map(String::as_str);
                let texts = [j.log.as_str(), j.name.as_str()].into_iter().chain(names);
                texts.flat_map(|t| [t, "\n"])
            })
            .collect();
        let answer = without_quotes(&diagnosis.root_cause, &log);
        report.results.push(Scored {
            case: case.clone(),
            diagnosis,
            verdict: None,
        });
        if status == Standing::Failed {
            bail!("the worker did not finish: {why}");
        }
        if status == Standing::Unfinished || answer.is_empty() {
            return Ok(());
        }
        let mut judge = self.judge(&report.used)?;
        let verdict = judge.ask(&answer, &fix).await;
        report.used.requests += u64::from(judge.sent);
        if let Some(c) = judge.meter.as_ref().map(Meter::cost) {
            report
                .used
                .add(c.input_tokens, c.output_tokens, c.spent_micro);
        }
        report.results.last_mut().expect("just pushed").verdict = Some(verdict?);
        Ok(())
    }

    /// What is left of the run's requests, tokens and money; an error when one is used up.
    fn left(&self, used: &Used) -> Result<(u64, u64, Option<f64>)> {
        let requests = self.plan.max_requests.saturating_sub(used.requests);
        let tokens = used.input_tokens + used.output_tokens;
        let tokens = self.plan.max_tokens.saturating_sub(tokens);
        let cost = self
            .plan
            .max_cost
            .map(|c| c - used.cost_micro as f64 / 1e6)
            .filter(|c| *c > 0.0);
        if requests == 0 || tokens == 0 || (self.plan.max_cost.is_some() && cost.is_none()) {
            bail!("the eval's limit is used up");
        }
        Ok((requests, tokens, cost))
    }

    /// The worker's limits: one request of what is left stays for the judge.
    fn task(&self, used: &Used) -> Result<Task> {
        let (requests, tokens, max_cost) = self.left(used)?;
        if requests < 2 {
            bail!("the eval's limit leaves no request for the judge");
        }
        Ok(Task {
            name: String::new(),
            repo: PathBuf::new(),
            base: String::new(),
            workers_dir: PathBuf::new(),
            prompt_file: PathBuf::new(),
            provider: self.plan.worker.provider.clone(),
            model: Some(self.plan.worker.model.clone()),
            zwinger: self.plan.zwinger.clone(),
            tools: Vec::new(),
            max_steps: 20,
            max_tokens: Some(tokens),
            max_requests: (requests - 1).min(20),
            timeout_secs: 600,
            no_progress_secs: 120,
            grace_secs: 15,
            request_timeout_secs: 120,
            prices_file: max_cost.and(self.prices_path()?),
            max_cost,
            deny: self.plan.deny.clone(),
        })
    }

    fn prices_path(&self) -> Result<Option<PathBuf>> {
        let Some(file) = &self.plan.prices_file else {
            return Ok(None);
        };
        Ok(Some(std::path::absolute(self.dir.join(file))?))
    }

    /// A meter for `m` with `cap`; none without a cap.
    fn meter(&self, m: &Model, cap: Option<f64>) -> Result<Option<Meter>> {
        let Some(cap) = cap else {
            return Ok(None);
        };
        let Some(file) = self.prices_path()? else {
            bail!("the eval plan: max_cost needs prices_file");
        };
        let price = PriceTable::load(&file)?.price(&m.provider, &m.model)?;
        Meter::new(price, cap).map(Some)
    }

    fn judge(&self, used: &Used) -> Result<Judge> {
        let (_, max_tokens, max_cost) = self.left(used)?;
        let m = &self.plan.judge;
        let p: &ProviderConfig = provider::find(&self.config.providers, &m.provider)?;
        let meter = self.meter(m, max_cost)?;
        Ok(Judge {
            url: p.chat_url()?,
            token: p.token()?,
            model: m.model.clone(),
            timeout: Duration::from_secs(120),
            max_tokens,
            meter,
            sent: false,
        })
    }
}

impl Used {
    fn add(&mut self, input: u64, output: u64, micro: u64) {
        self.input_tokens += input;
        self.output_tokens += output;
        self.cost_micro += micro;
    }
}

fn score(results: &[Scored]) -> Score {
    let agree = |s: &&Scored| {
        s.verdict
            .as_ref()
            .is_some_and(|v| v.verdict == Agreement::Agree)
    };
    let agreed: Vec<&Scored> = results.iter().filter(agree).collect();
    let supported = |s: &&&Scored| s.diagnosis.status == Standing::Supported;
    Score {
        agreed_supported: agreed.iter().filter(supported).count(),
        ..Score::of(agreed.len(), results.len())
    }
}

impl Score {
    fn of(agreed: usize, total: usize) -> Self {
        let under_half = agreed * 2 < total;
        let decisive = total >= DECIDING_CASES;
        Self {
            agreed,
            agreed_supported: 0,
            total,
            under_half,
            decisive,
            retire: under_half && decisive,
        }
    }
}

/// The report as JSON on stdout. Exit 0 for a whole run, 3 when it stopped early, 2 for a plan
/// that cannot be used, 1 for an error.
pub async fn run_cli(plan: &Path, config: Option<PathBuf>, approved: Option<String>) -> i32 {
    let ready = crate::exec::load_config(config.as_deref())
        .and_then(|config| load(plan, config, approved))
        .and_then(|r| Ok((r, std::env::current_exe()?)));
    let (ready, re_bin) = match ready {
        Ok(ready) => ready,
        Err(e) => {
            eprintln!("re eval: {e:#}");
            return 2;
        }
    };
    match ready.run(&re_bin).await {
        Ok(report) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).expect("a report serializes")
            );
            if report.score.is_some() { 0 } else { 3 }
        }
        Err(e) => {
            eprintln!("re eval: {e:#}");
            1
        }
    }
}

/// `--fetch`: the files written, one path a line. Exit 0 when every case was saved, 1 when not,
/// 2 for a plan that cannot be used.
pub async fn fetch_cli(plan: &Path, config: Option<PathBuf>) -> i32 {
    let ready = crate::exec::load_config(config.as_deref())
        .and_then(|config| read_plan(plan, config, None));
    let (code, e) = match ready {
        Err(e) => (2, e),
        Ok(ready) => match ready.fetch().await {
            Ok(files) => {
                for f in files {
                    println!("{}", f.display());
                }
                return 0;
            }
            Err(e) => (1, e),
        },
    };
    eprintln!("re eval: {e:#}");
    code
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;

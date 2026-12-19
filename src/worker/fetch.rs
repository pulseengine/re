//! Fetch the logs of a failed CI run from GitHub, scrubbed (REQ-WORKER-001, REQ-WORKER-002).
//!
//! Only a repository on the allow list and public on GitHub is read, and its visibility is
//! asked again right before the logs. A private, a missing and an unlisted repository get the
//! same refusal. The log download redirects to a storage host: only the configured ones are
//! followed, and the token is not sent there. Job names, step names and logs all pass
//! [`scrub`] before they are returned; nothing unscrubbed leaves this module, errors included.

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};

use super::scrub::{Counts, scrub};

/// Where GitHub keeps job logs: a redirect goes to one of these or their subdomains.
pub const LOG_HOSTS: &[&str] = &["blob.core.windows.net", "actions.githubusercontent.com"];

/// Pages of 100 jobs read at most; a run with more is refused.
const MAX_PAGES: u64 = 10;

/// The most bytes of a fix's text and diff together: a model reads all of it.
pub const MAX_FIX_BYTES: usize = 64 * 1024;

/// GitHub, and what may be read from it.
pub struct Source {
    /// `https://api.github.com`, without a trailing slash.
    pub api: String,
    /// A token that can read public repositories; empty sends none.
    pub token: String,
    /// The repositories (`owner/name`) that may be read.
    pub allow: Vec<String>,
    pub log_hosts: Vec<String>,
    /// The most bytes of logs one run may have. A larger run is refused, not cut: a cut could
    /// take away the start of a key block, and the scrubber would not know the rest.
    pub max_log_bytes: usize,
    pub timeout: Duration,
}

/// One failed run, scrubbed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Fetched {
    pub repo: String,
    pub run_id: u64,
    pub attempt: u64,
    pub head_sha: String,
    pub jobs: Vec<JobLog>,
    pub scrubbed: Counts,
}

/// One failed job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobLog {
    pub name: String,
    pub failing_steps: Vec<String>,
    pub log: String,
}

#[derive(Deserialize)]
struct Repo {
    private: bool,
    visibility: String,
}

#[derive(Deserialize)]
struct Run {
    run_attempt: u64,
    head_sha: String,
    status: String,
    conclusion: Option<String>,
}

#[derive(Deserialize)]
struct Jobs {
    total_count: u64,
    jobs: Vec<Job>,
}

#[derive(Deserialize)]
struct Job {
    id: u64,
    name: String,
    conclusion: Option<String>,
    #[serde(default)]
    steps: Vec<Step>,
}

#[derive(Deserialize)]
struct Step {
    name: String,
    conclusion: Option<String>,
}

fn failed(conclusion: &Option<String>) -> bool {
    matches!(conclusion.as_deref(), Some("failure" | "timed_out"))
}

/// Refuse `repo` unless it is on the allow list and public now.
pub async fn require_public(source: &Source, repo: &str) -> Result<()> {
    Hub::new(source)?.require_public(repo).await
}

/// Fetch run `run_id` of `repo`: its failed jobs with their scrubbed logs.
pub async fn fetch(source: &Source, repo: &str, run_id: u64) -> Result<Fetched> {
    let hub = Hub::new(source)?;
    hub.require_public(repo).await?;
    let run: Run = hub
        .json(&format!("/repos/{repo}/actions/runs/{run_id}"))
        .await?;
    if run.status != "completed" || !failed(&run.conclusion) {
        bail!("run {run_id} is not a finished, failed run");
    }
    let jobs = hub.failed_jobs(repo, run_id, run.run_attempt).await?;
    if jobs.is_empty() {
        bail!("run {run_id} has no failed job");
    }
    hub.require_public(repo).await?;
    let mut counts = Counts::default();
    let mut clean = |text: &str| {
        let (out, n) = scrub(&plain(text));
        counts.add(&n);
        out
    };
    let mut left = source.max_log_bytes;
    let mut out = Vec::new();
    for job in jobs {
        let raw = hub.log(repo, job.id, left).await?;
        left -= raw.len();
        let steps = job.steps.iter().filter(|s| failed(&s.conclusion));
        out.push(JobLog {
            name: clean(&job.name),
            failing_steps: steps.map(|s| clean(&s.name)).collect(),
            log: clean(&String::from_utf8_lossy(&raw)),
        });
    }
    Ok(Fetched {
        repo: repo.to_string(),
        run_id,
        attempt: run.run_attempt,
        head_sha: run.head_sha,
        jobs: out,
        scrubbed: counts,
    })
}

/// A merged pull request, scrubbed: what the eval's judge sees of the fix.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FixPr {
    pub title: String,
    pub body: String,
    pub diff: String,
}

#[derive(Deserialize)]
struct Pull {
    title: String,
    body: Option<String>,
    merged: bool,
}

/// Fetch pull request `number` of `repo`; refused unless it was merged.
pub async fn fix_pr(source: &Source, repo: &str, number: u64) -> Result<FixPr> {
    let hub = Hub::new(source)?;
    hub.require_public(repo).await?;
    let path = format!("/repos/{repo}/pulls/{number}");
    let pull: Pull = hub.json(&path).await?;
    if !pull.merged {
        bail!("pull request {number} is not merged");
    }
    let diff = hub.get_as(&path, "application/vnd.github.diff").await?;
    let diff = whole(diff, MAX_FIX_BYTES).await?;
    let body = pull.body.unwrap_or_default();
    if body.len() + diff.len() > MAX_FIX_BYTES {
        bail!("pull request {number} is too long for the judge");
    }
    let clean = |text: &str| scrub(&plain(text)).0;
    Ok(FixPr {
        title: clean(&pull.title),
        body: clean(&body),
        diff: clean(&String::from_utf8_lossy(&diff)),
    })
}

/// Outside text as plain text: no terminal codes (ECMA-48: control sequences, operating system
/// commands, short escapes), no other control characters, and no timestamp at the start of a
/// line. A bare carriage return ends a line, as it does on a terminal. This comes before the
/// scrubber, so nothing inside or right before a token can hide it.
fn plain(text: &str) -> String {
    static CODE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?:\x1b\[|\x{9b})[0-?]*[ -/]*[@-~]",
            r"|(?:\x1b[\]PX^_]|[\x{9d}\x{90}\x{98}\x{9e}\x{9f}])",
            r"[^\x07\x1b\x{9c}\n]*(?:\x07|\x1b\\|\x{9c})?",
            r"|\x1b[ -/]*[0-~]"
        ))
        .expect("a fixed pattern")
    });
    static STAMP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?m)^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d+Z ?").expect("a fixed pattern")
    });
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    // What shows nothing goes first, so it cannot break up a code either.
    let text: String = text
        .chars()
        .filter(|c| {
            matches!(c, '\n' | '\t' | '\x07' | '\x1b' | '\u{80}'..='\u{9f}') || !hidden_char(*c)
        })
        .collect();
    let text = CODE.replace_all(&text, "");
    let text: String = text
        .chars()
        .filter(|c| matches!(c, '\n' | '\t') || !hidden_char(*c))
        .collect();
    STAMP.replace_all(&text, "").into_owned()
}

/// A character that shows nothing: a control or a Unicode format character.
fn hidden_char(c: char) -> bool {
    static FORMAT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\p{Cf}$").expect("a fixed pattern"));
    c.is_control() || (!c.is_ascii() && FORMAT.is_match(c.encode_utf8(&mut [0; 4])))
}

/// `owner/name` in GitHub's characters, so a name cannot change the request's path.
fn valid_repo(repo: &str) -> bool {
    let part = |s: &str| {
        !s.is_empty()
            && !s.starts_with('.')
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    repo.split_once('/')
        .is_some_and(|(owner, name)| part(owner) && part(name))
}

struct Hub<'a> {
    source: &'a Source,
    http: reqwest::Client,
}

impl<'a> Hub<'a> {
    fn new(source: &'a Source) -> Result<Self> {
        let hosts = source.log_hosts.clone();
        let secure = source.api.starts_with("https://");
        // reqwest drops the Authorization header when a redirect leaves the host.
        let policy = reqwest::redirect::Policy::custom(move |next| {
            let host = next.url().host_str().unwrap_or("");
            let known = hosts.iter().any(|h| {
                host.strip_suffix(h.as_str())
                    .is_some_and(|sub| sub.is_empty() || sub.ends_with('.'))
            });
            if !known || (secure && next.url().scheme() != "https") || next.previous().len() > 3 {
                return next.error("a redirect to a host that is not allowed");
            }
            next.follow()
        });
        let http = reqwest::Client::builder()
            .user_agent("re-worker")
            .timeout(source.timeout)
            .redirect(policy)
            .build()?;
        Ok(Self { source, http })
    }

    /// The same refusal for every repository that may not be read, whatever the reason.
    async fn require_public(&self, repo: &str) -> Result<()> {
        let refused = || anyhow!("the repository is not one this worker may read");
        if !valid_repo(repo) || !self.source.allow.iter().any(|a| a == repo) {
            return Err(refused());
        }
        let r = self.get(&format!("/repos/{repo}")).await?;
        if matches!(r.status().as_u16(), 301 | 403 | 404 | 451) {
            return Err(refused());
        }
        let r: Repo = body(r).await?;
        if r.private || r.visibility != "public" {
            return Err(refused());
        }
        Ok(())
    }

    async fn failed_jobs(&self, repo: &str, run_id: u64, attempt: u64) -> Result<Vec<Job>> {
        let mut out = Vec::new();
        let mut seen = 0;
        for page in 1..=MAX_PAGES {
            let path = format!(
                "/repos/{repo}/actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100&page={page}"
            );
            let got: Jobs = self.json(&path).await?;
            seen += got.jobs.len() as u64;
            let empty = got.jobs.is_empty();
            out.extend(got.jobs.into_iter().filter(|j| failed(&j.conclusion)));
            if seen >= got.total_count {
                return Ok(out);
            }
            if empty {
                break;
            }
        }
        bail!("run {run_id}: its list of jobs is incomplete or too long")
    }

    /// A job's raw log, at most `max` bytes.
    async fn log(&self, repo: &str, job: u64, max: usize) -> Result<Vec<u8>> {
        whole(
            self.get(&format!("/repos/{repo}/actions/jobs/{job}/logs"))
                .await?,
            max,
        )
        .await
        .with_context(|| format!("the log of job {job}"))
    }

    async fn json<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T> {
        body(self.get(path).await?).await
    }

    async fn get(&self, path: &str) -> Result<reqwest::Response> {
        self.get_as(path, "application/vnd.github+json").await
    }

    async fn get_as(&self, path: &str, accept: &str) -> Result<reqwest::Response> {
        let mut req = self
            .http
            .get(format!("{}{path}", self.source.api))
            .header("Accept", accept);
        if !self.source.token.is_empty() {
            req = req.bearer_auth(&self.source.token);
        }
        req.send().await.map_err(hidden)
    }
}

/// A successful answer's whole body; refused when it is over `max` bytes.
async fn whole(mut r: reqwest::Response, max: usize) -> Result<Vec<u8>> {
    if !r.status().is_success() {
        bail!("GitHub answered HTTP {}", r.status().as_u16());
    }
    let mut out = Vec::new();
    while let Some(chunk) = r.chunk().await.map_err(hidden)? {
        if out.len() + chunk.len() > max {
            bail!("the text is larger than the limit");
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

async fn body<T: serde::de::DeserializeOwned>(r: reqwest::Response) -> Result<T> {
    if !r.status().is_success() {
        bail!("GitHub answered HTTP {}", r.status().as_u16());
    }
    r.json().await.map_err(hidden)
}

/// A request error without its URL: a storage URL carries a signature that grants access.
fn hidden(e: reqwest::Error) -> anyhow::Error {
    anyhow!(
        "GitHub request failed: {:#}",
        anyhow::Error::from(e.without_url())
    )
}

#[cfg(test)]
#[path = "fetch_tests.rs"]
mod tests;

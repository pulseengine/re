//! `re worker TASK.yaml`: run one confined worker from a task file and print its report.
//!
//! The task file is YAML 1.2 (read with rivet-yaml, the fleet's parser), so `yes`, `no`,
//! `on` and `off` are strings, and a duplicate key is an error.
//!
//! ```yaml
//! name: ci-diagnosis-1               # branch re-worker/<name>
//! repo: /srv/checkouts/project       # absolute
//! base: main
//! workers_dir: /srv/re-workers       # absolute, outside the repository
//! prompt_file: prompt.md             # relative to the task file
//! provider: mistral                  # a provider from re's config; its token stays here
//! model: mistral-small-latest        # optional; the provider's model otherwise
//! zwinger: /usr/local/bin/zwinger    # absolute
//! tools: [read, search]
//! max_steps: 20
//! max_tokens: 200000                 # optional
//! max_requests: 20
//! timeout_secs: 600                  # re exec's own limit
//! no_progress_secs: 120              # silence before a stop
//! grace_secs: 10                     # stop before kill
//! request_timeout_secs: 120          # one provider request
//! prices_file: prices.yaml          # optional, relative to the task file; see `meter`
//! max_cost: 0.50                     # optional, in the table's currency; needs prices_file
//! deny: [/srv/secrets]               # optional: existing absolute paths, no patterns; the
//!                                    # pre-flight check must confirm zwinger refuses read and write,
//!                                    # and a path zwinger cannot deny stops the run
//! ```
//!
//! The report goes to stdout as one JSON object. Exit 0 done, 3 incomplete, 1 failed, 2 for a
//! task file or config that cannot be used.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use super::host::Upstream;
use super::meter::{Meter, PriceTable};
use super::profile;
use super::run::{Spec, Status, run};

/// One task file.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    pub name: String,
    pub repo: PathBuf,
    #[serde(default = "main_branch")]
    pub base: String,
    pub workers_dir: PathBuf,
    pub prompt_file: PathBuf,
    pub provider: String,
    #[serde(default)]
    pub model: Option<String>,
    pub zwinger: PathBuf,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default = "default_steps")]
    pub max_steps: u32,
    #[serde(default)]
    pub max_tokens: Option<u64>,
    #[serde(default = "default_requests")]
    pub max_requests: u64,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "default_no_progress")]
    pub no_progress_secs: u64,
    #[serde(default = "default_grace")]
    pub grace_secs: u64,
    #[serde(default = "default_request_timeout")]
    pub request_timeout_secs: u64,
    #[serde(default)]
    pub prices_file: Option<PathBuf>,
    #[serde(default)]
    pub max_cost: Option<f64>,
    /// Absolute paths the worker must neither read nor write, on top of the token files. Each
    /// must exist: see [`denied`].
    #[serde(default)]
    pub deny: Vec<PathBuf>,
}

fn main_branch() -> String {
    "main".into()
}
fn default_steps() -> u32 {
    20
}
fn default_requests() -> u64 {
    20
}
fn default_timeout() -> u64 {
    600
}
fn default_no_progress() -> u64 {
    120
}
fn default_grace() -> u64 {
    10
}
fn default_request_timeout() -> u64 {
    120
}

/// Read and check the task file at `path`.
pub fn load(path: &Path) -> Result<Task> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("task file {}", path.display()))?;
    let task: Task =
        rivet_yaml::from_str(&text).with_context(|| format!("task file {}", path.display()))?;
    for (what, p) in [
        ("repo", &task.repo),
        ("workers_dir", &task.workers_dir),
        ("zwinger", &task.zwinger),
    ] {
        if !p.is_absolute() {
            bail!(
                "task file: {what} must be an absolute path: {}",
                p.display()
            );
        }
    }
    if task.max_requests == 0 || task.max_steps == 0 {
        bail!("task file: max_requests and max_steps must be at least 1");
    }
    Ok(task)
}

/// What the worker's profile denies: every provider's token file and every path in the task's
/// `deny`. A path that is relative, missing, a pattern or has a `..` is refused, so a misspelled
/// one cannot pass for a denied one. One this user may not look at is not missing: it stays,
/// with a warning. The message names a `deny` entry by its path, and a token file only by its
/// provider: someone may have put the token itself there.
pub(crate) fn denied(
    providers: &[crate::provider::ProviderConfig],
    deny: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    let mut all = secrets(providers);
    for p in deny {
        if !p.is_absolute() {
            bail!("deny: {} is not an absolute path", p.display());
        }
        all.push((p.clone(), format!("deny: {}", p.display())));
    }
    let mut out = Vec::new();
    for (p, what) in all {
        if let Err(why) = profile::literal(&p) {
            bail!("{what} {why}");
        }
        if profile::is_missing(&p) {
            bail!("{what} does not exist");
        }
        if let Err(e) = p.metadata() {
            tracing::warn!("worker: {what} is denied, but its spelling is unchecked: {e}");
        }
        out.push(p);
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// The token files of every configured provider, not only the task's: each as an absolute path
/// and, when it is a link, as the file it points to too.
fn secrets(providers: &[crate::provider::ProviderConfig]) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    for q in providers {
        if !q.token_file.trim().is_empty() && q.token_path().is_none() {
            tracing::warn!(provider = %q.name, "worker: its token file is unknown here (variable empty or not set), so no profile denies it");
        }
    }
    for (q, path) in providers.iter().filter_map(|q| Some((q, q.token_path()?))) {
        let what = match q.token_file.trim().strip_prefix('$') {
            Some(var) => format!("provider {}: the file named by ${var}", q.name),
            None => format!("provider {}: token_file", q.name),
        };
        let Ok(abs) = std::path::absolute(&path) else {
            continue;
        };
        if let Ok(real) = abs.canonicalize() {
            if real != abs {
                out.push((real, what.clone()));
            }
        }
        out.push((abs, what));
    }
    out
}

/// The run spec for `task`, read from `dir` (the task file's directory), with the provider
/// from `config` and `re_bin` as the worker binary.
pub fn spec(
    task: Task,
    dir: &Path,
    config: &crate::config::Config,
    re_bin: PathBuf,
) -> Result<Spec> {
    crate::provider::validate(&config.providers)?;
    let p = crate::provider::find(&config.providers, &task.provider)?;
    if !task.tools.is_empty() && !p.tools {
        bail!("provider {} does not support tools; drop tools", p.name);
    }
    let prompt_path = dir.join(&task.prompt_file);
    let prompt = std::fs::read_to_string(&prompt_path)
        .with_context(|| format!("prompt file {}", prompt_path.display()))?;
    if prompt.trim().is_empty() {
        bail!("prompt file {} is empty", prompt_path.display());
    }
    let model = task.model.clone().unwrap_or_else(|| p.model.clone());
    if model.is_empty() {
        bail!("provider {} names no model; set model in the task", p.name);
    }
    let meter = meter_for(&task, dir, p, &model)?;
    // Before a token is read, so that every provider's token file is checked the same way.
    let secrets = denied(&config.providers, &task.deny)?;
    let upstream = Upstream {
        url: p.chat_url()?,
        token: p.token()?,
        model,
        max_requests: task.max_requests,
        timeout: Duration::from_secs(task.request_timeout_secs),
        caps: p.caps(),
        meter,
    };
    Ok(Spec {
        name: task.name,
        repo: task.repo,
        base: task.base,
        workers_dir: task.workers_dir,
        prompt,
        tools: task.tools,
        max_steps: task.max_steps,
        max_tokens: task.max_tokens,
        timeout: Duration::from_secs(task.timeout_secs),
        no_progress: Duration::from_secs(task.no_progress_secs),
        grace: Duration::from_secs(task.grace_secs),
        zwinger: task.zwinger,
        re_bin,
        upstream,
        secrets,
    })
}

/// The cost meter `task` asks for: none without `max_cost`. With it, the price table must list
/// the provider and model, and the provider must report usage in its streamed answers.
fn meter_for(
    task: &Task,
    dir: &Path,
    p: &crate::provider::ProviderConfig,
    model: &str,
) -> Result<Option<Meter>> {
    let Some(cap) = task.max_cost else {
        if task.prices_file.is_some() {
            bail!("task file: prices_file without max_cost");
        }
        return Ok(None);
    };
    let Some(file) = &task.prices_file else {
        bail!("task file: max_cost needs prices_file");
    };
    if !p.stream_usage {
        bail!(
            "provider {} reports no usage (stream_usage = false); a cost cap needs it",
            p.name
        );
    }
    let table = PriceTable::load(&dir.join(file))?;
    let price = table.price(&p.name, model)?;
    Ok(Some(Meter::new(price, cap)?))
}

/// `--check`: the pre-start record on stdout; 0 when the worker could start.
async fn preflight(spec: &Spec) -> i32 {
    match super::preflight::check(spec).await {
        Ok(p) => {
            println!(
                "{}",
                serde_json::to_string(&p).expect("a record serializes")
            );
            if p.ok { 0 } else { 1 }
        }
        Err(e) => {
            eprintln!("re worker --check: {e:#}");
            1
        }
    }
}

/// The exit code for a report's status.
pub fn exit_code(status: Status) -> i32 {
    match status {
        Status::Done => 0,
        Status::Incomplete => 3,
        Status::Failed => 1,
    }
}

/// `re worker TASK`: the report on stdout, the exit code back. With `check`, only the checks
/// before start: their record on stdout, exit 0 when the worker could start, 1 when not.
pub async fn run_cli(task_path: &Path, config: Option<PathBuf>, check: bool) -> i32 {
    let prepared = (|| -> Result<Spec> {
        let task = load(task_path)?;
        let config = crate::exec::load_config(config.as_deref())?;
        let dir = task_path.parent().unwrap_or(Path::new("."));
        let re_bin = std::env::current_exe().context("the re binary's own path")?;
        spec(task, dir, &config, re_bin)
    })();
    let spec = match prepared {
        Ok(spec) => spec,
        Err(e) => {
            eprintln!("re worker: {e:#}");
            return 2;
        }
    };
    if check {
        return preflight(&spec).await;
    }
    match run(&spec).await {
        Ok(report) => {
            println!(
                "{}",
                serde_json::to_string(&report).expect("a report serializes")
            );
            exit_code(report.status)
        }
        Err(e) => {
            eprintln!("re worker: {e:#}");
            1
        }
    }
}

#[cfg(test)]
#[path = "cli_tests.rs"]
mod tests;

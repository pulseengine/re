//! Run one confined worker to the end and report what it left.
//!
//! The parent starts a relay, adds a worktree, writes and checks a zwinger profile, and
//! starts `zwinger run PROFILE -- re exec ...` with a cleaned environment. The worker's
//! only token is the relay's secret; its only writable place is its worktree. Each JSON
//! line it prints counts as progress. After `no_progress` with no line, the parent sends
//! SIGTERM (re exec then writes its final record with budget "stopped"); after `grace`
//! more, it kills the process. Whatever happened, the parent commits the worktree,
//! removes it, and returns a [`Report`] naming the branch and the status.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdout, Command};
use tokio::time::{Instant, timeout_at};

use super::profile::{self, ProfileSpec};
use super::relay::{self, Upstream};
use super::worktree::{self, Worktree};

/// What one worker is asked to do, and with what limits.
pub struct Spec {
    /// Branch- and path-safe name (see [`worktree::valid_name`]).
    pub name: String,
    pub repo: PathBuf,
    /// The commit-ish the worktree starts from.
    pub base: String,
    /// Where worktrees and worker directories go; outside the repository.
    pub workers_dir: PathBuf,
    pub prompt: String,
    pub tools: Vec<String>,
    pub max_steps: u32,
    pub max_tokens: Option<u64>,
    /// re exec's own wall-clock limit.
    pub timeout: Duration,
    /// Longest silence before the worker is asked to stop.
    pub no_progress: Duration,
    /// How long a stop request has before the process is killed.
    pub grace: Duration,
    pub zwinger: PathBuf,
    pub re_bin: PathBuf,
    pub upstream: Upstream,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// The worker answered.
    Done,
    /// It stopped on a budget, a timeout or a stop request; its partial work is committed.
    Incomplete,
    /// It failed, or never got going; anything it wrote is still committed for inspection.
    Failed,
}

/// The worker's result as the parent hands it on.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub name: String,
    pub status: Status,
    /// The branch holding the worker's commit; `None` when it changed nothing.
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub stat: String,
    pub answer: Option<String>,
    pub error: Option<String>,
    pub exit_code: Option<i32>,
    /// Why the parent stopped the worker, if it did.
    pub stopped: Option<String>,
    /// Model requests the relay forwarded and refused.
    pub forwarded: u64,
    pub refused: u64,
}

/// Map re exec's final record (or its absence) to a status.
pub fn status_of(last: Option<&Value>) -> Status {
    match last.and_then(|v| v["status"].as_str()) {
        Some("answered") | Some("refused") => Status::Done,
        Some("budget") => Status::Incomplete,
        _ => Status::Failed,
    }
}

/// Environment the worker gets: nothing inherited but a fixed PATH and the locale.
pub fn worker_env(home: &Path, secret: &str) -> Vec<(String, String)> {
    let mut env = vec![
        ("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin".into()),
        ("HOME".into(), home.display().to_string()),
        ("RE_API_TOKEN".into(), secret.to_string()),
    ];
    if let Ok(lang) = std::env::var("LANG") {
        env.push(("LANG".into(), lang));
    }
    env
}

/// Run the worker described by `spec` to the end.
pub async fn run(spec: &Spec) -> Result<Report> {
    let relay = relay::start(spec.upstream.clone()).await?;
    let wt = Worktree::create(&spec.repo, &spec.workers_dir, &spec.name, &spec.base).await?;
    let dir = spec.workers_dir.join(format!("{}.d", spec.name));
    std::fs::create_dir(&dir).context("worker: cannot create its directory")?;
    let dir = dir.canonicalize()?;
    let outcome = match prepare(spec, &wt, &dir, relay.port).await {
        Ok(profile) => {
            let at = Place {
                wt: &wt,
                dir: &dir,
                profile: &profile,
                port: relay.port,
                secret: relay.secret(),
            };
            supervise(spec, &at).await
        }
        Err(e) => Outcome::failed(e.to_string()),
    };
    let mut report = finish(spec, &wt, outcome).await?;
    report.forwarded = relay.forwarded();
    report.refused = relay.refused();
    Ok(report)
}

/// Write the config and the profile; zwinger must confirm the worktree is writable.
async fn prepare(spec: &Spec, wt: &Worktree, dir: &Path, port: u16) -> Result<PathBuf> {
    std::fs::write(dir.join("config.toml"), "")?;
    let reads = vec![spec.re_bin.canonicalize()?, dir.to_path_buf()];
    let git_dir = worktree::git_dir(&wt.repo).await?;
    let text = profile::render(&ProfileSpec {
        worktree: &wt.path,
        git_dir: &git_dir,
        reads,
        relay_port: port,
    })?;
    let path = profile::write(dir, &text)?;
    let want = [format!("write:{}", wt.path.display())];
    profile::check(&spec.zwinger, &path, &want)
        .await?
        .verdict()?;
    Ok(path)
}

/// What the supervised process produced.
struct Outcome {
    last: Option<Value>,
    exit_code: Option<i32>,
    stopped: Option<String>,
    error: Option<String>,
}

impl Outcome {
    fn failed(error: String) -> Self {
        Self {
            last: None,
            exit_code: None,
            stopped: None,
            error: Some(error),
        }
    }
}

fn exec_args(spec: &Spec, wt: &Worktree, dir: &Path, port: u16) -> Vec<String> {
    let mut a: Vec<String> = vec![
        "--config".into(),
        dir.join("config.toml").display().to_string(),
    ];
    a.extend(["exec".into(), "--file".into(), "-".into()]);
    a.extend(["--server-url".into(), format!("http://127.0.0.1:{port}")]);
    a.extend(["--model".into(), "relay".into()]);
    a.extend(["--root".into(), wt.path.display().to_string()]);
    a.extend(["--max-steps".into(), spec.max_steps.to_string()]);
    a.extend(["--timeout".into(), spec.timeout.as_secs().to_string()]);
    if let Some(t) = spec.max_tokens {
        a.extend(["--max-tokens".into(), t.to_string()]);
    }
    if !spec.tools.is_empty() {
        a.extend(["--tools".into(), spec.tools.join(",")]);
    }
    a
}

/// Where the worker runs: its worktree, its directory, its profile, and the relay it may reach.
struct Place<'a> {
    wt: &'a Worktree,
    dir: &'a Path,
    profile: &'a Path,
    port: u16,
    secret: &'a str,
}

async fn supervise(spec: &Spec, at: &Place<'_>) -> Outcome {
    match spawn(spec, at).await {
        Ok((group, out)) => watch(group, out, spec.no_progress, spec.grace).await,
        Err(e) => Outcome::failed(e.to_string()),
    }
}

/// The worker and the keeper that leads its process group. The keeper (`/bin/sleep`) is
/// reaped last, so the group id cannot be reused while the parent still signals it.
struct Group {
    child: Child,
    keeper: Child,
    pgid: u32,
}

async fn spawn(spec: &Spec, at: &Place<'_>) -> Result<(Group, ChildStdout)> {
    let log = std::fs::File::create(at.dir.join("stderr.log"))?;
    let keeper = Command::new("/bin/sleep")
        .arg("86400")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .context("worker: cannot start the group keeper")?;
    let pgid = keeper.id().context("worker: keeper has no pid")?;
    let mut child = Command::new(&spec.zwinger)
        .arg("run")
        .arg(at.profile)
        .arg("--")
        .arg(&spec.re_bin)
        .args(exec_args(spec, at.wt, at.dir, at.port))
        .env_clear()
        .envs(worker_env(at.dir, at.secret))
        .current_dir(&at.wt.path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(log))
        .kill_on_drop(true)
        .process_group(pgid as i32)
        .spawn()
        .context("worker: cannot start zwinger")?;
    let mut stdin = child.stdin.take().context("worker: no stdin")?;
    stdin.write_all(spec.prompt.as_bytes()).await?;
    drop(stdin);
    let out = child.stdout.take().context("worker: no stdout")?;
    Ok((
        Group {
            child,
            keeper,
            pgid,
        },
        out,
    ))
}

/// Read JSON lines until the process ends. Silence for `no_progress` sends SIGTERM;
/// `grace` after that, the process is killed.
async fn watch(mut g: Group, out: ChildStdout, no_progress: Duration, grace: Duration) -> Outcome {
    let mut lines = BufReader::new(out).lines();
    let mut o = Outcome {
        last: None,
        exit_code: None,
        stopped: None,
        error: None,
    };
    if !read_until(&mut lines, &mut o.last, None, no_progress).await {
        o.stopped = Some(format!("no progress for {} s", no_progress.as_secs()));
        signal_group(g.pgid, "-TERM");
        let deadline = Instant::now() + grace;
        if !read_until(&mut lines, &mut o.last, Some(deadline), grace).await {
            signal_group(g.pgid, "-KILL");
            o.error = Some("killed after the stop grace period".into());
        }
    }
    o.exit_code = g.child.wait().await.ok().and_then(|s| s.code());
    // Anything the worker left in its group goes too, before the parent commits. The keeper
    // is still unreaped, so the group id is still this group's.
    signal_group(g.pgid, "-KILL");
    let _ = g.keeper.wait().await;
    o
}

/// Read lines, keeping the last `final` record. True at end of output; false when a gap
/// of `gap` passes with no line, or `deadline` passes.
async fn read_until(
    lines: &mut Lines<BufReader<ChildStdout>>,
    last: &mut Option<Value>,
    deadline: Option<Instant>,
    gap: Duration,
) -> bool {
    loop {
        let by = deadline.map_or(Instant::now() + gap, |d| d.min(Instant::now() + gap));
        match timeout_at(by, lines.next_line()).await {
            Err(_) => return false,
            Ok(Ok(Some(line))) => {
                let Ok(v) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if v["type"] == "final" {
                    *last = Some(v);
                }
            }
            Ok(_) => return true,
        }
    }
}

/// Signal the worker's whole process group (it was started as a group leader).
fn signal_group(pid: u32, sig: &str) {
    let _ = std::process::Command::new("/bin/kill")
        .args([sig, "--", &format!("-{pid}")])
        .status();
}

/// Commit what the worker left, remove its worktree, and build the report.
async fn finish(spec: &Spec, wt: &Worktree, o: Outcome) -> Result<Report> {
    let status = match (&o.error, status_of(o.last.as_ref())) {
        (Some(_), _) if o.last.is_none() => Status::Failed,
        (_, s) => s,
    };
    let first = spec.prompt.lines().next().unwrap_or("").chars().take(72);
    let message = format!(
        "re worker {}: {:?}\n\n{}",
        spec.name,
        status,
        first.collect::<String>()
    );
    let c = wt.commit(&message).await?;
    wt.remove(c.sha.is_some()).await?;
    let field = |k: &str| {
        o.last
            .as_ref()
            .and_then(|v| v[k].as_str())
            .map(String::from)
    };
    Ok(Report {
        name: spec.name.clone(),
        status,
        branch: c.sha.as_ref().map(|_| wt.branch.clone()),
        commit: c.sha,
        stat: c.stat,
        answer: field("answer"),
        error: o.error.or_else(|| field("error")),
        exit_code: o.exit_code,
        stopped: o.stopped,
        forwarded: 0,
        refused: 0,
    })
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;

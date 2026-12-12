//! A [`Worker`] that runs each turn as a `re exec` child process.
//!
//! A child, not the library call in this process: killing the child stops the turn at
//! once, whatever it is doing (dropping the future kills it), the child's own budgets
//! (`--max-steps`, `--max-tokens`, `--timeout`) apply unchanged, and a sandboxed worker
//! later replaces the command line, not this contract. The prompt goes in on stdin (not
//! argv, which other users can read); the answer comes from the `final` JSON record.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::local::Worker;
use super::{BoxFuture, ReplyStatus, TurnOutcome, Usage};
use crate::{exec, handover};

/// Time past the child's own `--timeout` before it is killed from outside.
pub const KILL_GRACE: Duration = Duration::from_secs(20);

/// Most bytes of the child's stdout read; a run record past this is a failure.
const MAX_STDOUT: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ExecWorker {
    /// The `re` binary.
    pub exe: PathBuf,
    /// Passed as `--config` before the subcommand, if set.
    pub config: Option<PathBuf>,
    /// `re exec` flags (tools, root, provider, budgets), without the prompt.
    pub exec_args: Vec<OsString>,
    /// Variables that may carry a token: never in the child's environment, handed over on its
    /// stdin instead ([`crate::handover`]).
    pub token_vars: Vec<String>,
    /// The child's `--timeout`; the outer kill comes [`KILL_GRACE`] later.
    pub timeout: Duration,
}

impl Worker for ExecWorker {
    fn run_turn(&self, body: String) -> BoxFuture<'static, TurnOutcome> {
        let me = self.clone();
        Box::pin(async move {
            match tokio::time::timeout(me.timeout + KILL_GRACE, me.run_child(body)).await {
                Ok(Ok(out)) => out,
                Ok(Err(e)) => TurnOutcome::failed(format!("worker: {e:#}")),
                Err(_) => TurnOutcome::failed("worker did not finish in time and was stopped"),
            }
        })
    }
}

impl ExecWorker {
    /// The child's command line; with `tokens`, it expects the hand-over line on stdin.
    fn command(&self, tokens: bool) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(&self.exe);
        if let Some(c) = &self.config {
            cmd.arg("--config").arg(c);
        }
        cmd.arg("exec")
            .args(&self.exec_args)
            .args(["--file", "-"])
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit()) // logs; an MCP server may write them to stderr
            .kill_on_drop(true);
        if tokens {
            cmd.arg("--tokens-on-stdin");
        }
        for v in &self.token_vars {
            cmd.env_remove(v);
        }
        cmd
    }

    async fn run_child(&self, body: String) -> anyhow::Result<TurnOutcome> {
        let tokens = handover::line(&self.token_vars, |v| std::env::var(v).ok());
        let (mut child, mut stdin) =
            spawn_retrying(|| spawn_with_stdin(self.command(tokens.is_some()))).await?;
        let stdout = child.stdout.take().expect("piped stdout");
        let write = async move {
            // A child that exits early closes its stdin; its final record says why.
            let head = tokens.unwrap_or_default();
            if stdin.write_all(head.as_bytes()).await.is_ok() {
                let _ = stdin.write_all(body.as_bytes()).await;
            }
        };
        let mut text = String::new();
        let read = async {
            let mut stdout = stdout;
            let read = (&mut stdout)
                .take(MAX_STDOUT)
                .read_to_string(&mut text)
                .await;
            // Past the cap the rest is drained, so the child never blocks on a full pipe.
            let _ = tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await;
            read
        };
        let ((), read) = tokio::join!(write, read);
        read?;
        let status = child.wait().await?;
        Ok(outcome_from_run(&text, status.code()))
    }
}

/// Spawn with a stdin only this process and the child hold: a socket pair, which no other
/// process can open through `/proc/<pid>/fd` as it could a pipe.
#[cfg(unix)]
fn spawn_with_stdin(
    mut cmd: tokio::process::Command,
) -> std::io::Result<(tokio::process::Child, tokio::net::UnixStream)> {
    let (ours, theirs) = std::os::unix::net::UnixStream::pair()?;
    ours.set_nonblocking(true)?;
    let ours = tokio::net::UnixStream::from_std(ours)?;
    cmd.stdin(std::os::fd::OwnedFd::from(theirs));
    // `cmd` is dropped on return, and with it this process's copy of the child's end.
    Ok((cmd.spawn()?, ours))
}

#[cfg(not(unix))]
fn spawn_with_stdin(
    mut cmd: tokio::process::Command,
) -> std::io::Result<(tokio::process::Child, tokio::process::ChildStdin)> {
    let mut child = cmd.stdin(Stdio::piped()).spawn()?;
    let stdin = child.stdin.take().expect("piped stdin");
    Ok((child, stdin))
}

/// Spawn, retrying a few times while the executable is busy (ETXTBSY): on Linux a file
/// just written, or a binary just rebuilt, is briefly busy while any process forked in that
/// window still holds the writer's descriptor.
async fn spawn_retrying<T>(mut spawn: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    const ETXTBSY: i32 = 26; // Linux and macOS
    let mut tries = 0;
    loop {
        match spawn() {
            Err(e) if e.raw_os_error() == Some(ETXTBSY) && tries < 5 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(20 << tries)).await;
            }
            r => return r,
        }
    }
}

/// The outcome of one `re exec` run, from its stdout and exit code.
pub fn outcome_from_run(stdout: &str, code: Option<i32>) -> TurnOutcome {
    let last = stdout
        .lines()
        .rev()
        .find_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["type"] == "final");
    match last {
        Some(fin) => outcome_from_final(&fin),
        None => TurnOutcome::failed(match code {
            Some(c) => format!("worker exited with code {c} and no final record"),
            None => "worker was killed before it answered".to_string(),
        }),
    }
}

/// Map a `final` record: 0 done; 3 (budget) and 4 (refused tool) incomplete; else failed.
pub fn outcome_from_final(fin: &Value) -> TurnOutcome {
    let answer = fin["answer"].as_str().unwrap_or("").trim();
    let error = fin["error"].as_str().unwrap_or("").trim();
    let code = fin["exit_code"].as_i64().unwrap_or(-1);
    let (status, text) = match i32::try_from(code).unwrap_or(-1) {
        exec::EXIT_ANSWERED => (ReplyStatus::Done, answer.to_string()),
        exec::EXIT_BUDGET => {
            let why = fin["budget"].as_str().unwrap_or("budget");
            let note = format!("stopped by the {why} budget");
            (ReplyStatus::Incomplete, with_partial(&note, answer))
        }
        exec::EXIT_REFUSED => {
            let n = fin["refused_calls"].as_u64().unwrap_or(0);
            let note = format!("{n} tool call(s) outside this agent's tools were refused");
            (ReplyStatus::Incomplete, with_partial(&note, answer))
        }
        exec::EXIT_BAD_ARGS => (ReplyStatus::Failed, format!("bad request: {error}")),
        _ if error.is_empty() => (ReplyStatus::Failed, "the turn failed".to_string()),
        _ => (ReplyStatus::Failed, error.to_string()),
    };
    TurnOutcome {
        status,
        text,
        usage: Usage {
            prompt_tokens: fin["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
            completion_tokens: fin["usage"]["completion_tokens"].as_u64().unwrap_or(0),
            calls: fin["usage"]["calls"].as_u64().unwrap_or(0),
        },
    }
}

fn with_partial(note: &str, answer: &str) -> String {
    if answer.is_empty() {
        note.to_string()
    } else {
        format!("{note}. Partial answer:\n{answer}")
    }
}

#[cfg(test)]
#[path = "exec_worker_tests.rs"]
mod tests;

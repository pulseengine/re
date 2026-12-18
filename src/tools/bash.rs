//! The bash tool: shell command execution with timeout, output caps and a one-line summary.

use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;

use super::fsops::arg_str;
use super::lsp_report::FileStamp;
use super::{Registry, ToolOutcome, cap, first_line_capped, first_nonempty};

pub(super) const BASH_DEFAULT_TIMEOUT_SECS: u64 = 60;
pub(super) const BASH_MAX_TIMEOUT_SECS: u64 = 300;
const BASH_STREAM_CAP_CHARS: usize = 8_000; // per-stream cap, before the global OUTPUT_CAP_CHARS

impl Registry {
    /// The bash tool: run the command, then refresh language servers for files it edited
    /// (sed/tee/etc.). Bounded and best-effort; awaited so tests observe it deterministically.
    ///
    /// Confined, `cancel` ends the command at once: a worker's parent kills the worker when a
    /// stop takes longer than a grace period. Dropping the run kills its process group.
    pub(super) async fn bash_tool(
        &self,
        args: &Value,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> ToolOutcome {
        let run = self.run_bash(args);
        let out = if self.confined {
            crate::agent::until_cancelled(run, cancel)
                .await
                .unwrap_or_else(|| ToolOutcome::err("cancelled"))
        } else {
            run.await
        };
        if let Some(before) = out.lsp_before.as_ref() {
            self.notify_lsp_bash_edits(before).await;
        }
        out
    }

    /// Snapshot file mtimes BEFORE spawning so we can tell afterwards which files the
    /// command touched (edits via sed/awk/tee/etc. bypass the write/edit tools and would
    /// never reach a language server otherwise). Best effort: fs errors just mean no refresh.
    /// Skipped without a language server: nothing would consume it. The walk is synchronous
    /// file I/O, so it runs on the blocking pool; on this current-thread runtime it would
    /// otherwise stall key handling for as long as the walk takes.
    async fn bash_snapshot(&self) -> Option<FileStamp> {
        if self.lsp.is_some() {
            Some(self.snapshot_blocking().await)
        } else {
            None
        }
    }

    /// Run a shell command in the workspace root. Async-native rather than spawn_blocking:
    /// `timeout` + `kill_on_drop` manage the child process directly.
    pub(super) async fn run_bash(&self, args: &Value) -> ToolOutcome {
        let command = match arg_str(args, "command") {
            Ok(c) => c.to_string(),
            Err(e) => return ToolOutcome::err(format!("{e:#}")),
        };
        if command.trim().is_empty() {
            return ToolOutcome::err("command is empty");
        }
        let timeout_secs = args
            .get("timeout")
            .and_then(Value::as_u64)
            .unwrap_or(BASH_DEFAULT_TIMEOUT_SECS)
            .clamp(1, BASH_MAX_TIMEOUT_SECS);

        let before = self.bash_snapshot().await;

        let mut cmd = shell_command(&command);
        if self.confined {
            keep_only(&mut cmd, &[SHELL_ENV]);
        }
        // Confined, the command runs in a process group led by a watchdog, so what it starts in
        // the background is killed with it (below), and also if re itself is killed outright.
        #[cfg(unix)]
        let (_watch, lead) = match self.confined {
            true => super::watchdog::lead(&mut cmd),
            false => (None, None),
        };
        #[cfg(not(unix))]
        let lead: Option<u32> = None;
        let child = match cmd
            .current_dir(&self.root)
            // Never re's own stdin: under a worker it carries the model channel.
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => return ToolOutcome::err(format!("failed to start shell: {e}")),
        };
        // Killed when this future ends in any way: done, timed out, or dropped by a cancel.
        let _group = lead
            .or(child.id())
            .filter(|_| self.confined)
            .map(GroupGuard);

        match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait_with_output())
            .await
        {
            Err(_) => timed_out(timeout_secs),
            Ok(Err(e)) => ToolOutcome::err(format!("shell failed: {e}")),
            Ok(Ok(out)) => finished_outcome(out, before),
        }
    }
}

/// The command ran past its timeout and was killed.
fn timed_out(secs: u64) -> ToolOutcome {
    ToolOutcome {
        ok: false,
        output: format!("error: command timed out after {secs}s"),
        diff: None,
        summary: format!("bash timed out ({secs}s)"),
        lsp_before: None,
    }
}

/// Unix: /bin/sh -c. Windows: powershell.exe (5.1 ships with the OS; pwsh is not assumed).
/// -NoProfile keeps startup fast and profile side effects out.
fn shell_command(command: &str) -> tokio::process::Command {
    if cfg!(windows) {
        let mut c = tokio::process::Command::new("powershell.exe");
        c.arg("-NoProfile").arg("-Command").arg(command);
        c
    } else {
        let mut c = tokio::process::Command::new("/bin/sh");
        c.arg("-c").arg(command);
        c
    }
}

/// The command finished: exit code, capped streams and the one-line summary.
fn finished_outcome(out: std::process::Output, before: Option<FileStamp>) -> ToolOutcome {
    let code = out.status.code().unwrap_or(-1);
    let stdout = cap_stream(&String::from_utf8_lossy(&out.stdout));
    let stderr = cap_stream(&String::from_utf8_lossy(&out.stderr));
    let mut parts = vec![format!("exit code: {code}")];
    if !stdout.is_empty() {
        parts.push(format!("stdout:\n{stdout}"));
    }
    if !stderr.is_empty() {
        parts.push(format!("stderr:\n{stderr}"));
    }
    if parts.len() == 1 {
        parts.push("(no output)".into());
    }
    ToolOutcome {
        lsp_before: before,
        ok: code == 0,
        output: cap(&parts.join("\n")),
        diff: None,
        summary: bash_summary(code, &stdout, &stderr),
    }
}

/// Trim trailing newlines and cap one shell stream for the model.
fn cap_stream(s: &str) -> String {
    let t = s.trim_end_matches('\n');
    if t.chars().count() <= BASH_STREAM_CAP_CHARS {
        t.to_string()
    } else {
        let head: String = t.chars().take(BASH_STREAM_CAP_CHARS).collect();
        format!("{head}\n… [truncated at {} chars]", BASH_STREAM_CAP_CHARS)
    }
}

/// One-line transcript summary for a bash call.
fn bash_summary(code: i32, stdout: &str, stderr: &str) -> String {
    if code == 0 {
        match first_nonempty(stdout) {
            "" => "(no output)".into(),
            l => first_line_capped(l, 60),
        }
    } else {
        let detail = first_nonempty(stderr);
        if detail.is_empty() {
            format!("exit {code}")
        } else {
            format!("exit {code}: {}", first_line_capped(detail, 50))
        }
    }
}

/// Kills the process group it names when dropped.
struct GroupGuard(u32);

impl Drop for GroupGuard {
    fn drop(&mut self) {
        kill_group(self.0);
    }
}

/// SIGKILL to the process group `pgid` leads; one already gone is fine.
fn kill_group(pgid: u32) {
    #[cfg(unix)]
    if let Ok(pgid) = libc::pid_t::try_from(pgid) {
        // SAFETY: killpg only sends a signal.
        unsafe { libc::killpg(pgid, libc::SIGKILL) };
    }
    #[cfg(not(unix))]
    let _ = pgid;
}

/// What a confined run's curl keeps on top of [`SHELL_ENV`]: the proxy and CA settings it
/// needs to reach the web, and nothing that could carry a token.
pub(super) const CURL_ENV: &[&str] = &[
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "CURL_CA_BUNDLE",
];

/// Variables a confined run's shell commands keep; every other one, provider tokens and the
/// variables that name token files included, is dropped.
pub(super) const SHELL_ENV: &[&str] = &["PATH", "HOME", "LANG", "LC_ALL", "TERM", "TMPDIR"];

/// Clear `cmd`'s environment, then pass on only the named variables that re itself has.
pub(super) fn keep_only(cmd: &mut tokio::process::Command, lists: &[&[&str]]) {
    cmd.env_clear();
    for k in lists.iter().flat_map(|l| l.iter()) {
        if let Some(v) = std::env::var_os(k) {
            cmd.env(k, v);
        }
    }
}

//! A confined shell command's process group must not outlive re, however re ends. The group
//! guard in `run_bash` kills the group when the call ends, but a guard is a destructor: a
//! SIGKILL to re (a worker's time limit, an OOM kill) skips it. So the group is led by a small
//! watchdog shell that holds the read end of a pipe whose write end only re has. When re dies,
//! the kernel closes the write end, the watchdog's `read` returns, and it kills its own group.
//!
//! Limit: a command can leave the group on purpose (`setsid`) or kill the watchdog, since it
//! runs as the same user; containing a hostile command is the outer sandbox's job.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::Stdio;

/// The watchdog process (leader of the new group) and the write end re keeps open.
pub(super) struct Watchdog {
    pub(super) child: tokio::process::Child,
    pub(super) _alive: OwnedFd,
}

/// Start a watchdog that leads a new process group; `None` if it cannot start (the command
/// then runs in a group of its own, as before).
pub(super) fn start() -> Option<Watchdog> {
    let mut fds = [0; 2];
    // SAFETY: pipe writes two fds into the array; the result is checked.
    if unsafe { pipe_cloexec(&mut fds) } != 0 {
        return None;
    }
    // SAFETY: both fds are fresh and owned only here.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    let r = read.as_raw_fd();
    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.args(["-c", "read _ <&3; kill -s KILL 0"])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true);
    // SAFETY: only async-signal-safe calls (dup2, fcntl) between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if r == 3 {
                if libc::fcntl(3, libc::F_SETFD, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            } else if libc::dup2(r, 3) != 3 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().ok()?;
    drop(read);
    Some(Watchdog {
        child,
        _alive: write,
    })
}

/// Put `cmd` in a process group led by a new watchdog. Returns the watchdog (keep it until the
/// group is killed) and the group id; without a watchdog, `cmd` leads a group of its own and
/// the id is `None` (the caller uses the child's pid).
pub(super) fn lead(cmd: &mut tokio::process::Command) -> (Option<Watchdog>, Option<u32>) {
    let watch = start();
    let id = watch.as_ref().and_then(|w| w.child.id());
    cmd.process_group(id.and_then(|p| i32::try_from(p).ok()).unwrap_or(0));
    (watch, id)
}

#[cfg(target_os = "linux")]
unsafe fn pipe_cloexec(fds: &mut [libc::c_int; 2]) -> libc::c_int {
    unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }
}

/// macOS has no pipe2; the flags are set right after. A fork in that gap can inherit them,
/// which delays the watchdog only until that child execs or exits.
#[cfg(not(target_os = "linux"))]
unsafe fn pipe_cloexec(fds: &mut [libc::c_int; 2]) -> libc::c_int {
    unsafe {
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return -1;
        }
        for fd in *fds {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    fn base() -> PathBuf {
        std::env::temp_dir().join(format!("re-watchdog-{}", std::process::id()))
    }

    /// Gone, or a zombie waiting for init: either way it no longer runs.
    fn running(pid: &str) -> bool {
        #[cfg(target_os = "linux")]
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            // The state follows the command name, which is in parentheses.
            return !stat
                .rsplit_once(") ")
                .is_some_and(|(_, s)| s.starts_with('Z'));
        }
        let pid: libc::pid_t = pid.parse().unwrap();
        // SAFETY: signal 0 only checks that the process exists.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    /// re is SIGKILLed while a confined command's background job runs: no destructor runs,
    /// and the job still dies, because the watchdog sees the pipe close.
    #[test]
    fn a_background_job_dies_when_re_is_killed_outright() {
        let dir = base();
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut helper = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tools::watchdog::tests::helper_runs_a_background_job",
            ])
            .args(["--ignored", "--nocapture", "--test-threads=1"])
            .env("RE_WATCHDOG_DIR", &dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pidfile = dir.join("job.pid");
        let t = Instant::now();
        let pid = loop {
            match std::fs::read_to_string(&pidfile) {
                Ok(p) if p.ends_with('\n') => break p.trim().to_string(),
                _ if t.elapsed() > Duration::from_secs(20) => panic!("the helper never started"),
                _ => std::thread::sleep(Duration::from_millis(50)),
            }
        };
        assert!(running(&pid), "the job should run before the kill");
        helper.kill().unwrap(); // SIGKILL
        helper.wait().unwrap();
        let t = Instant::now();
        while running(&pid) && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let alive = running(&pid);
        if alive {
            let _ = std::process::Command::new("kill")
                .args(["-9", &pid])
                .status();
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!alive, "the background job outlived re");
    }

    #[tokio::test]
    #[ignore = "run by a_background_job_dies_when_re_is_killed_outright"]
    async fn helper_runs_a_background_job() {
        let Some(dir) = std::env::var_os("RE_WATCHDOG_DIR").map(PathBuf::from) else {
            return;
        };
        let reg = crate::tools::Registry::confined(dir.clone(), &["bash".into()]);
        let cmd = "sleep 300 & echo $! > job.tmp && mv job.tmp job.pid; wait";
        let _ = reg
            .run(
                "bash",
                &serde_json::json!({ "command": cmd, "timeout": 120 }),
            )
            .await;
    }
}

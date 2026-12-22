use super::*;
use std::os::unix::fs::PermissionsExt;

fn sh(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn script(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A fake zwinger: `check` grants every `--require` except one on a path that the profile
/// lists under deny_read (unless the path holds `leaky`); `run PROFILE -- CMD...` execs CMD
/// unconfined.
const FAKE_ZWINGER: &str = r#"
if [ "$1" = check ]; then
  prof=$2; shift 4
  reqs=""; all=ok
  while [ $# -gt 0 ]; do
    r=$2; shift 2
    acc=${r%%:*}; p=${r#*:}; ok=true
    if grep '^deny_read:' "$prof" | grep -qF "\"$p\""; then
      case "$p" in *leaky*) ;; *) ok=false; all=unmet ;; esac
    fi
    reqs="$reqs${reqs:+,}{\"access\":\"$acc\",\"path\":\"$p\",\"allowed\":$ok}"
  done
  echo "{\"schema\":\"zwinger-check/1\",\"result\":\"$all\",\"refusal\":null,\"requires\":[$reqs]}"
  exit 0
fi
printf "%s\n" "$@" > "$HOME/argv.txt"
shift 3
exec "$@"
"#;

/// A fake `re` that speaks the model channel: the prompt in `--file` picks the behaviour.
const FAKE_RE: &str = r#"
while [ $# -gt 0 ]; do [ "$1" = --file ] && pf="$2"; shift; done
p=$(cat "$pf")
fin() { printf '{"type":"final","v":1,"record":%s}\n' "$1"; }
case "$p" in
linger*)
  m=${p#linger }
  (sleep 1; touch "$m") </dev/null >/dev/null 2>&1 &
  fin '{"status":"answered","exit_code":0,"answer":"bye"}'
  exit 0 ;;
env*)
  env > env.txt
  fin '{"status":"answered","exit_code":0,"answer":"env"}'
  exit 0 ;;
answer*)
  echo edited > out.txt
  fin '{"status":"answered","exit_code":0,"answer":"did it"}'
  exit 0 ;;
ask*)
  printf '{"type":"request","v":1,"id":1,"body":{"model":"relay","messages":[]}}\n'
  read -r resp
  printf '%s\n' "$resp" > resp.txt
  fin '{"status":"answered","exit_code":0,"answer":"asked"}'
  exit 0 ;;
quitter*)
  # Breaks the channel and is gone before the parent can kill it.
  echo quit > quit.txt
  echo 'not the protocol'
  exit 0 ;;
chatter*)
  # The file first: once the line below is out, the parent may kill this process at once.
  echo chatter > chatter.txt
  echo '{"type":"start"}'
  sleep 30 ;;
stall*)
  trap 'fin "{\"status\":\"budget\",\"exit_code\":3,\"budget\":\"stopped\"}"; exit 3' TERM
  echo half > half.txt
  while :; do sleep 1; done ;;
leak75*)
  echo leaked > leaked.txt
  fin '{"status":"answered","exit_code":0,"answer":"looks fine"}'
  exit 75 ;;
busy*)
  trap 'fin "{\"status\":\"budget\",\"exit_code\":3,\"budget\":\"stopped\"}"; exit 3' TERM
  i=1
  while :; do
    printf '{"type":"request","v":1,"id":%d,"body":{"model":"relay","messages":[]}}\n' $i
    read -r resp
    i=$((i + 1))
    sleep 0.1
  done ;;
deaf*)
  trap '' TERM
  while :; do sleep 1; done ;;
*)
  echo "boom" >&2
  exit 1 ;;
esac
"#;

fn setup(tag: &str, prompt: &str) -> Spec {
    let base = std::env::temp_dir().join(format!("re-run-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let (repo, workers, bin) = (base.join("repo"), base.join("workers"), base.join("bin"));
    for d in [&repo, &workers, &bin] {
        std::fs::create_dir_all(d).unwrap();
    }
    sh(&repo, &["init", "-q", "-b", "main"]);
    for (k, v) in [
        ("user.name", "t"),
        ("user.email", "t@example.invalid"),
        ("commit.gpgsign", "false"),
    ] {
        sh(&repo, &["config", k, v]);
    }
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    sh(&repo, &["add", "a.txt"]);
    sh(&repo, &["commit", "-q", "-m", "first"]);
    script(&bin.join("zwinger"), FAKE_ZWINGER);
    script(&bin.join("re"), FAKE_RE);
    Spec {
        name: tag.into(),
        repo,
        base: "main".into(),
        workers_dir: workers,
        prompt: prompt.into(),
        tools: vec!["read".into(), "write".into()],
        max_steps: 5,
        max_tokens: None,
        timeout: Duration::from_secs(60),
        // Generous, so a loaded machine never stops a worker that is just slow to start;
        // the stop tests set their own short windows.
        no_progress: Duration::from_secs(5),
        grace: Duration::from_secs(3),
        zwinger: bin.join("zwinger"),
        re_bin: bin.join("re"),
        secrets: vec![],
        upstream: Upstream {
            url: "http://127.0.0.1:9/v1/chat/completions".into(),
            token: String::new(),
            model: "m".into(),
            max_requests: 3,
            timeout: Duration::from_secs(10),
            caps: Default::default(),
            meter: None,
        },
    }
}

#[tokio::test]
async fn an_answered_worker_is_done_and_its_edit_is_on_its_branch() {
    let spec = setup("done", "answer please");
    let r = run(&spec).await.unwrap();
    assert_eq!(r.status, Status::Done, "{r:?}");
    assert_eq!(r.answer.as_deref(), Some("did it"));
    assert_eq!(r.branch.as_deref(), Some("re-worker/done"));
    assert_eq!(r.stopped, None);
    assert_eq!(
        sh(&spec.repo, &["show", "re-worker/done:out.txt"]),
        "edited"
    );
    assert!(!spec.workers_dir.join("done").exists(), "worktree removed");
}

/// Short stop windows, for the tests about the stop itself. Long enough that a loaded host has
/// run the fake worker's first lines (its TERM trap) before the stop arrives: at 500 ms a
/// stop could land before the trap, and the worker died of the signal instead of handling it.
fn quick(mut spec: Spec) -> Spec {
    spec.no_progress = Duration::from_secs(2);
    spec.grace = Duration::from_secs(2);
    spec
}

#[tokio::test]
async fn a_silent_worker_is_stopped_and_its_partial_work_kept() {
    let spec = quick(setup("stall", "stall here"));
    let started = std::time::Instant::now();
    let r = run(&spec).await.unwrap();
    assert_eq!(r.status, Status::Incomplete, "{r:?}");
    assert!(
        r.stopped.as_deref().unwrap().contains("no progress"),
        "{r:?}"
    );
    assert_eq!(r.exit_code, Some(3));
    assert_eq!(
        sh(&spec.repo, &["show", "re-worker/stall:half.txt"]),
        "half"
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn a_worker_that_ignores_the_stop_is_killed_after_the_grace() {
    let spec = quick(setup("deaf", "deaf one"));
    let started = std::time::Instant::now();
    let r = run(&spec).await.unwrap();
    assert_eq!(r.status, Status::Failed, "{r:?}");
    assert!(r.error.as_deref().unwrap().contains("killed"), "{r:?}");
    assert_eq!(r.branch, None, "nothing written, no branch");
    assert!(
        r.error
            .as_deref()
            .unwrap()
            .contains("zwinger ended by signal 9"),
        "{r:?}"
    );
    assert!(
        r.left_worktree.as_ref().is_some_and(|p| p.is_dir()),
        "{r:?}"
    );
    let el = started.elapsed();
    assert!(
        el >= Duration::from_secs(4) && el < Duration::from_secs(10),
        "{el:?}"
    );
}

#[tokio::test]
async fn a_crashing_worker_fails_without_a_branch() {
    let spec = setup("crash", "anything else");
    let r = run(&spec).await.unwrap();
    assert_eq!(r.status, Status::Failed, "{r:?}");
    assert_eq!(r.exit_code, Some(1));
    assert_eq!(r.branch, None);
    let log = std::fs::read_to_string(spec.workers_dir.join("crash.d/stderr.log")).unwrap();
    assert!(log.contains("boom"), "{log}");
}

#[test]
fn the_final_record_decides_the_status() {
    let v = |s: &str| serde_json::json!({ "type": "final", "status": s });
    assert_eq!(status_of(Some(&v("answered"))), Status::Done);
    assert_eq!(status_of(Some(&v("refused"))), Status::Done);
    assert_eq!(status_of(Some(&v("budget"))), Status::Incomplete);
    assert_eq!(status_of(Some(&v("error"))), Status::Failed);
    assert_eq!(status_of(None), Status::Failed);
}

#[test]
fn the_worker_environment_holds_no_token_at_all() {
    let env = worker_env(Path::new("/w/x.d"));
    for (k, _) in &env {
        assert!(["PATH", "HOME", "LANG"].contains(&k.as_str()), "{k}");
    }
}

#[tokio::test]
async fn the_spawned_worker_sees_only_the_clean_environment() {
    let mut spec = setup("env", "env dump");
    // The parent holds both a token and cargo's variables, so both checks below can fail.
    spec.upstream.token = "tok-planted-7f3a".into();
    assert!(
        std::env::var_os("CARGO_MANIFEST_DIR").is_some(),
        "precondition"
    );
    let r = run(&spec).await.unwrap();
    assert_eq!(r.status, Status::Done, "{r:?}");
    let env = sh(&spec.repo, &["show", "re-worker/env:env.txt"]);
    assert!(
        !env.contains("CARGO"),
        "cargo's variables leaked into the worker: {env}"
    );
    let argv = std::fs::read_to_string(spec.workers_dir.join("env.d/argv.txt")).unwrap();
    for (what, text) in [("environment", &env), ("arguments", &argv)] {
        assert!(
            !text.contains("tok-planted-7f3a"),
            "the token reached the worker's {what}: {text}"
        );
    }
    assert!(env.contains("PATH=/usr/bin:/bin:/usr/sbin:/sbin"), "{env}");
}

#[tokio::test]
async fn processes_the_worker_left_behind_die_before_the_parent_commits() {
    let mut spec = setup("linger", "");
    let marker = spec.workers_dir.join("late-write");
    spec.prompt = format!("linger {}", marker.display());
    let r = run(&spec).await.unwrap();
    assert_eq!(r.stopped, None, "the worker ended by itself: {r:?}");
    assert_eq!(r.status, Status::Done, "{r:?}");
    tokio::time::sleep(Duration::from_millis(1800)).await;
    assert!(!marker.exists(), "a background process outlived the worker");
}

#[tokio::test]
async fn zwinger_gets_the_checked_profile_and_re_its_exec_arguments() {
    let mut spec = setup("argv", "answer");
    spec.max_tokens = Some(500);
    let r = run(&spec).await.unwrap();
    assert_eq!(r.status, Status::Done, "{r:?}");
    let dir = spec.workers_dir.join("argv.d");
    let argv = std::fs::read_to_string(dir.join("argv.txt")).unwrap();
    let a: Vec<&str> = argv.lines().collect();
    assert_eq!(a[0], "run");
    assert!(Path::new(a[1]).is_file(), "profile {:?}", a[1]);
    assert!(a[1].starts_with(dir.to_str().unwrap()), "{:?}", a[1]);
    assert_eq!(a[2], "--");
    assert_eq!(a[3], spec.re_bin.to_str().unwrap());
    let rest = a[4..].join(" ");
    let config = dir.join("config.toml");
    for want in [
        format!(
            "--config {} exec --model-channel stdio --file {} --events {} --model relay --root ",
            config.display(),
            dir.join("prompt.txt").display(),
            dir.join("out/events.jsonl").display()
        ),
        " --max-steps 5 --timeout 60 --max-tokens 500 --tools read,write".into(),
    ] {
        assert!(rest.contains(&want), "{want:?} not in {rest:?}");
    }
    assert!(rest.ends_with("--tools read,write"), "{rest}");
    // The events file must be writable under the profile: its directory is a write grant.
    let profile = std::fs::read_to_string(a[1]).unwrap();
    let write = profile.lines().find(|l| l.starts_with("write:")).unwrap();
    let out = format!("\"{}\"", dir.join("out").display());
    assert!(write.contains(&out), "{out} not in {write}");
    spec.tools.clear();
    spec.name = "argv2".into();
    run(&spec).await.unwrap();
    let argv = std::fs::read_to_string(spec.workers_dir.join("argv2.d/argv.txt")).unwrap();
    assert!(!argv.contains("--tools"), "{argv}");
    assert!(!argv.contains("--unconfined-shell"), "{argv}");
    spec.tools = vec!["read".into(), "bash".into()];
    spec.name = "argv3".into();
    run(&spec).await.unwrap();
    let argv = std::fs::read_to_string(spec.workers_dir.join("argv3.d/argv.txt")).unwrap();
    assert!(
        argv.contains("--unconfined-shell"),
        "a bash task runs under zwinger: {argv}"
    );
}

#[tokio::test]
async fn a_worker_asks_the_model_through_the_parent_and_gets_its_answer_on_stdin() {
    let spec = setup("ask", "ask the model");
    let r = run(&spec).await.unwrap();
    assert_eq!(r.status, Status::Done, "{r:?}");
    assert_eq!((r.forwarded, r.refused), (1, 0));
    let resp = sh(&spec.repo, &["show", "re-worker/ask:resp.txt"]);
    // The setup's upstream is unreachable, so the parent answers with its generic 502.
    assert!(
        resp.contains("\"type\":\"response\"") && resp.contains("\"status\":502"),
        "{resp}"
    );
}

#[tokio::test]
async fn a_worker_that_writes_anything_but_the_protocol_is_killed() {
    let spec = setup("chatter", "chatter away");
    let started = std::time::Instant::now();
    let r = run(&spec).await.unwrap();
    assert_eq!(r.status, Status::Failed, "{r:?}");
    let e = r.error.as_deref().unwrap();
    assert!(e.contains("breaking the model channel"), "{e}");
    assert_eq!(r.refused, 1);
    // Killed, so the worktree is untrusted: no commit, no branch, left in place.
    assert_eq!(r.branch, None);
    let left = r.left_worktree.clone().expect("the worktree is named");
    assert!(
        left.join("chatter.txt").is_file(),
        "left as it is: {left:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "killed at once, not after its sleep"
    );
}

#[tokio::test]
async fn after_zwinger_exit_75_the_parent_runs_no_git_on_the_worktree() {
    let spec = setup("leak", "leak75");
    let r = run(&spec).await.unwrap();
    assert_eq!(
        r.status,
        Status::Failed,
        "even with an answered final record: {r:?}"
    );
    assert_eq!(r.exit_code, Some(75));
    assert_eq!((r.branch.as_deref(), r.commit.as_deref()), (None, None));
    assert!(r.error.as_deref().unwrap().contains("exit 75"), "{r:?}");
    let left = r.left_worktree.clone().expect("the worktree is named");
    assert!(
        left.join("leaked.txt").is_file(),
        "not committed, not removed: {left:?}"
    );
    // The branch exists since the worktree was added; it must still be at the base.
    let tip = sh(&spec.repo, &["rev-parse", "re-worker/leak"]);
    assert_eq!(
        tip,
        sh(&spec.repo, &["rev-parse", "main"]),
        "nothing committed"
    );
}

/// A worker that keeps making progress is still stopped at its time limit: the parent holds
/// it to `timeout`, whatever the worker does.
#[tokio::test]
async fn a_busy_worker_is_stopped_at_its_time_limit() {
    let mut spec = quick(setup("busy", "busy forever"));
    spec.timeout = Duration::from_secs(1);
    spec.no_progress = Duration::from_secs(5);
    spec.upstream.max_requests = 10_000;
    let started = std::time::Instant::now();
    let r = tokio::time::timeout(Duration::from_secs(15), run(&spec))
        .await
        .expect("the parent never stopped a busy worker")
        .unwrap();
    assert_eq!(r.stopped.as_deref(), Some("past its time limit"), "{r:?}");
    assert_eq!(r.status, Status::Incomplete, "{r:?}");
    let el = started.elapsed();
    assert!(
        el >= Duration::from_secs(1) && el < Duration::from_secs(6),
        "{el:?}"
    );
}

#[tokio::test]
async fn a_log_keeps_at_most_its_cap_and_drains_the_rest() {
    let dir = std::env::temp_dir().join(format!("re-log-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("stderr.log");
    let log = tokio::fs::File::create(&path).await.unwrap();
    let (mut w, r) = tokio::io::duplex(64);
    let copy = tokio::spawn(keep_log(r, log, 100));
    use tokio::io::AsyncWriteExt;
    // Far more than the pipe holds: the writer finishes only if the rest is drained.
    let writer = async {
        for _ in 0..100 {
            w.write_all(&[b'e'; 1000]).await.unwrap();
        }
        drop(w);
    };
    tokio::time::timeout(Duration::from_secs(5), writer)
        .await
        .expect("the writer blocked: the log stopped reading at its cap");
    copy.await.unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 100);
    let _ = std::fs::remove_dir_all(&dir);
}

fn report(status: Status, spent: Option<&str>, left: bool) -> Report {
    Report {
        name: "r".into(),
        status,
        branch: None,
        commit: None,
        stat: String::new(),
        answer: None,
        error: None,
        exit_code: None,
        stopped: None,
        forwarded: 0,
        refused: 0,
        budget: None,
        left_worktree: left.then(|| PathBuf::from("/w")),
        cost: Some(super::super::meter::Cost {
            input_tokens: 0,
            output_tokens: 0,
            spent_micro: 0,
            cap_micro: 1,
            spent: spent.map(String::from),
        }),
    }
}

#[test]
fn a_run_the_cost_cap_ended_is_incomplete_unless_its_worktree_was_left() {
    let r = capped(report(Status::Failed, Some("the cost cap"), false));
    assert_eq!(
        (r.status, r.stopped.as_deref()),
        (Status::Incomplete, Some("cost cap"))
    );
    assert_eq!(
        capped(report(Status::Failed, Some("x"), true)).status,
        Status::Failed
    );
    assert_eq!(
        capped(report(Status::Failed, None, false)).status,
        Status::Failed
    );
    assert_eq!(
        capped(report(Status::Done, Some("x"), false)).status,
        Status::Done
    );
}

/// A denied path (here a 1777 directory, like a shared lock dir) is in the profile's deny list
/// and the pre-flight check proves zwinger refuses read and write on it; a profile zwinger
/// would still let through stops the run before the worker starts.
#[cfg(unix)]
#[tokio::test]
async fn denied_paths_are_proven_refused_before_the_worker_starts() {
    use std::os::unix::fs::PermissionsExt;
    let mut spec = setup("deny", "answer please");
    let lock = spec.workers_dir.parent().unwrap().join("shared-lock");
    std::fs::create_dir_all(&lock).unwrap();
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o1777)).unwrap();
    spec.secrets = vec![lock.clone()];
    let r = run(&spec).await.unwrap();
    assert_eq!(r.status, Status::Done, "{r:?}");
    let profile = std::fs::read_to_string(spec.workers_dir.join("deny.d/profile.yaml")).unwrap();
    let deny = profile
        .lines()
        .find(|l| l.starts_with("deny_read:"))
        .unwrap();
    assert!(deny.contains(&format!("\"{}\"", lock.display())), "{deny}");

    let mut spec = setup("deny-proof", "answer please");
    let leaky = spec.workers_dir.parent().unwrap().join("leaky-lock");
    std::fs::create_dir_all(&leaky).unwrap();
    spec.secrets = vec![leaky];
    let r = run(&spec).await.unwrap();
    assert_eq!(r.status, Status::Failed, "{r:?}");
    let e = r.error.unwrap_or_default();
    assert!(
        e.contains("does not deny") && e.contains("leaky-lock"),
        "{e}"
    );
    assert!(
        !spec.workers_dir.join("leak.d/argv.txt").exists(),
        "the worker started"
    );
}

/// `--check` proves the deny probes, starts no worker, asks no provider and leaves nothing
/// behind: a real run of the same task follows and completes.
#[tokio::test]
async fn the_check_proves_the_probes_and_leaves_nothing_behind() {
    let mut spec = setup("pre", "answer please");
    let lock = spec.workers_dir.parent().unwrap().join("pre-lock");
    std::fs::create_dir_all(&lock).unwrap();
    spec.secrets = vec![lock.clone()];
    let p = crate::worker::preflight::check(&spec).await.unwrap();
    assert!(p.ok, "{p:?}");
    let lock = lock.display().to_string();
    for access in ["read", "write"] {
        assert!(
            p.answers
                .iter()
                .any(|r| r.access == access && r.path == lock && !r.allowed),
            "{access} {lock} not refused: {p:?}"
        );
    }
    assert!(p.answers.iter().any(|r| r.access == "write" && r.allowed));
    let dir = spec.workers_dir.join("pre.d");
    assert!(!dir.exists(), "the worker's directory is left");
    assert!(
        !spec.workers_dir.join("pre").exists(),
        "the worktree is left"
    );
    let branches = sh(&spec.repo, &["branch", "--list", "re-worker/pre"]);
    assert!(branches.trim().is_empty(), "the branch is left: {branches}");
    let r = run(&spec).await.unwrap();
    assert_eq!(r.status, Status::Done, "a run after the check: {r:?}");
}

/// A deny path zwinger would allow: the check says so and nothing starts.
#[tokio::test]
async fn the_check_reports_a_path_zwinger_would_allow() {
    let mut spec = setup("preleak", "answer please");
    let leaky = spec.workers_dir.parent().unwrap().join("leaky-pre");
    std::fs::create_dir_all(&leaky).unwrap();
    spec.secrets = vec![leaky];
    let p = crate::worker::preflight::check(&spec).await.unwrap();
    assert!(!p.ok, "{p:?}");
    let e = p.error.unwrap();
    assert!(
        e.contains("does not deny") && e.contains("leaky-pre"),
        "{e}"
    );
    assert!(!spec.workers_dir.join("preleak.d").exists());
}

/// A worker that breaks the channel and exits at once, before the parent's kill: the run is
/// still failed for the violation (not done because it exited 0), its worktree is left as it
/// is, untrusted, and nothing hangs on the gone process group.
#[tokio::test]
async fn a_violator_that_exits_before_the_kill_still_fails_for_the_violation() {
    let spec = setup("quitter", "quitter now");
    let started = std::time::Instant::now();
    let r = run(&spec).await.unwrap();
    assert_eq!(r.status, Status::Failed, "{r:?}");
    let e = r.error.as_deref().unwrap();
    assert!(e.contains("breaking the model channel"), "{e}");
    assert_eq!(r.branch, None, "an untrusted worktree is not committed");
    let left = r.left_worktree.clone().expect("the worktree is named");
    assert!(left.join("quit.txt").is_file(), "left as it is: {left:?}");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
}

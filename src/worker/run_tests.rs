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

/// A fake zwinger: `check` approves, `run PROFILE -- CMD...` execs CMD unconfined.
const FAKE_ZWINGER: &str = r#"
if [ "$1" = check ]; then
  echo '{"schema":"zwinger-check/1","result":"ok","refusal":null,"requires":[{"access":"write","path":"w","allowed":true}]}'
  exit 0
fi
printf "%s\n" "$@" > "$HOME/argv.txt"
shift 3
exec "$@"
"#;

/// A fake `re`: the prompt on stdin picks the behaviour.
const FAKE_RE: &str = r#"
p=$(cat)
case "$p" in
linger*)
  m=${p#linger }
  (sleep 1; touch "$m") </dev/null >/dev/null 2>&1 &
  echo '{"type":"final","status":"answered","exit_code":0,"answer":"bye"}'
  exit 0 ;;
env*)
  env > env.txt
  echo '{"type":"final","status":"answered","exit_code":0,"answer":"env"}'
  exit 0 ;;
answer*)
  echo '{"type":"start"}'
  echo edited > out.txt
  echo '{"type":"final","status":"answered","exit_code":0,"answer":"did it"}'
  exit 0 ;;
stall*)
  trap 'echo "{\"type\":\"final\",\"status\":\"budget\",\"exit_code\":3,\"budget\":\"stopped\"}"; exit 3' TERM
  echo '{"type":"start"}'
  echo half > half.txt
  while :; do sleep 1; done ;;
deaf*)
  trap '' TERM
  echo '{"type":"start"}'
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
        upstream: Upstream {
            url: "http://127.0.0.1:9/v1/chat/completions".into(),
            token: String::new(),
            model: "m".into(),
            max_requests: 3,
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

/// Short stop windows, for the tests about the stop itself.
fn quick(mut spec: Spec) -> Spec {
    spec.no_progress = Duration::from_millis(500);
    spec.grace = Duration::from_millis(800);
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
        started.elapsed() < Duration::from_secs(5),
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
    let el = started.elapsed();
    assert!(
        el >= Duration::from_millis(1300) && el < Duration::from_secs(5),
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
fn the_worker_environment_holds_no_parent_secret() {
    let env = worker_env(Path::new("/w/x.d"), "relay-secret");
    let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
    for k in &keys {
        assert!(["PATH", "HOME", "RE_API_TOKEN", "LANG"].contains(k), "{k}");
    }
    let token = env.iter().find(|(k, _)| k == "RE_API_TOKEN").unwrap();
    assert_eq!(token.1, "relay-secret");
}

#[tokio::test]
async fn the_spawned_worker_sees_only_the_clean_environment() {
    let spec = setup("env", "env dump");
    let r = run(&spec).await.unwrap();
    assert_eq!(r.status, Status::Done, "{r:?}");
    let env = sh(&spec.repo, &["show", "re-worker/env:env.txt"]);
    assert!(
        !env.contains("CARGO"),
        "cargo's variables leaked into the worker: {env}"
    );
    let token = env
        .lines()
        .find_map(|l| l.strip_prefix("RE_API_TOKEN="))
        .unwrap();
    assert_eq!(token.len(), 32, "the relay secret, not a provider token");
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
            "--config {} exec --file - --server-url http://127.0.0.1:",
            config.display()
        ),
        " --model relay --root ".into(),
        " --max-steps 5 --timeout 60 --max-tokens 500 --tools read,write".into(),
    ] {
        assert!(rest.contains(&want), "{want:?} not in {rest:?}");
    }
    assert!(rest.ends_with("--tools read,write"), "{rest}");
    spec.tools.clear();
    spec.name = "argv2".into();
    run(&spec).await.unwrap();
    let argv = std::fs::read_to_string(spec.workers_dir.join("argv2.d/argv.txt")).unwrap();
    assert!(!argv.contains("--tools"), "{argv}");
}

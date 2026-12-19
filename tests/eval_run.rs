//! The eval end to end, for free: the real binary runs each case's worker under a fake zwinger
//! (no confinement; tests/worker_zwinger.rs covers that). GitHub and the models are local.
#![cfg(unix)]

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use re::config::Config;
use re::eval::run::{Ready, load};
use re::worker::diagnose::{PROMPT, Standing};

/// `check` grants every `--require` except one on a path the profile lists under deny_read.
const FAKE_ZWINGER: &str = r#"#!/bin/sh
if [ "$1" = check ]; then
  prof=$2; shift 4
  reqs=""; all=ok
  while [ $# -gt 0 ]; do
    r=$2; shift 2
    acc=${r%%:*}; p=${r#*:}; ok=true
    if grep '^deny_read:' "$prof" | grep -qF "\"$p\""; then ok=false; all=unmet; fi
    reqs="$reqs${reqs:+,}{\"access\":\"$acc\",\"path\":\"$p\",\"allowed\":$ok}"
  done
  echo "{\"schema\":\"zwinger-check/1\",\"result\":\"$all\",\"refusal\":null,\"requires\":[$reqs]}"
  exit 0
fi
shift 3
exec "$@"
"#;

type Seen = Arc<Mutex<Vec<String>>>;

/// A server on a thread: `answer(path, request)` gives each whole response.
fn serve(answer: impl Fn(&str, &str) -> String + Send + 'static) -> (String, Seen) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Seen::default();
    let log = seen.clone();
    std::thread::spawn(move || {
        for sock in listener.incoming() {
            let mut sock = sock.unwrap();
            let (mut buf, mut chunk) = (Vec::new(), [0u8; 8192]);
            loop {
                let n = sock.read(&mut chunk).unwrap_or(0);
                buf.extend_from_slice(&chunk[..n]);
                if n == 0 || whole(&String::from_utf8_lossy(&buf), buf.len()) {
                    break;
                }
            }
            let text = String::from_utf8_lossy(&buf).to_string();
            let path = text.split(' ').nth(1).unwrap_or("").to_string();
            log.lock().unwrap().push(text.clone());
            let _ = sock.write_all(answer(&path, &text).as_bytes());
        }
    });
    (url, seen)
}

fn whole(text: &str, len: usize) -> bool {
    text.find("\r\n\r\n").is_some_and(|i| {
        let body = text[..i].lines().find_map(|l| {
            let l = l.to_ascii_lowercase();
            l.strip_prefix("content-length:")?.trim().parse().ok()
        });
        len >= i + 4 + body.unwrap_or(0usize)
    })
}

fn http(status: &str, body: &str) -> String {
    let len = body.len();
    format!("HTTP/1.1 {status}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}")
}

fn github() -> String {
    github_seen().0
}

fn github_seen() -> (String, Seen) {
    serve(|path, request| {
        let body = match path {
            "/repos/o/r" => r#"{"private":false,"visibility":"public"}"#,
            p if p.ends_with("/logs") => "step one\nerror: THE-LOG-LINE\n",
            p if p.contains("/jobs?") => {
                r#"{"total_count":1,"jobs":[{"id":5,"name":"test","conclusion":"failure",
                    "steps":[{"name":"Run tests","conclusion":"failure"}]}]}"#
            }
            p if p.contains("/actions/runs/") => {
                r#"{"run_attempt":1,"head_sha":"abc","status":"completed","conclusion":"failure"}"#
            }
            _ if request.contains("github.diff") => "+the fixed line\n",
            _ => r#"{"title":"fix: THE-FIX","body":null,"merged":true}"#,
        };
        http("200 OK", body)
    })
}

/// One model server for both: the worker streams, the judge does not.
fn models(judge: &'static str) -> (String, Seen) {
    serve(move |_, request| {
        if request.contains("\"stream\":false") {
            return match judge {
                "" => http("429 Too Many Requests", "{}"),
                verdict => {
                    let said = format!(r#"{{"verdict":"{verdict}","reason":"r"}}"#);
                    let body = serde_json::json!({"choices": [{"message": {"content": said}}]});
                    http("200 OK", &body.to_string())
                }
            };
        }
        let text = "Run tests: THE-DIAGNOSIS\n> error: THE-LOG-LINE";
        let delta = serde_json::json!({"choices": [
            {"index": 0, "delta": {"content": text}, "finish_reason": "stop"}]});
        http("200 OK", &format!("data: {delta}\n\ndata: [DONE]\n\n"))
    })
}

struct World {
    base: PathBuf,
    ready: Ready,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn plan(base: &Path, url: &str) -> (PathBuf, Config) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::remove_dir_all(base);
    std::fs::create_dir_all(base).unwrap();
    let zwinger = base.join("zwinger");
    std::fs::write(&zwinger, FAKE_ZWINGER).unwrap();
    std::fs::set_permissions(&zwinger, std::fs::Permissions::from_mode(0o755)).unwrap();
    let cases =
        "cases:\n  - {repo: o/r, run_id: 1, fix_pr: 11}\n  - {repo: o/r, run_id: 2, fix_pr: 12}\n";
    std::fs::write(base.join("cases.yaml"), cases).unwrap();
    let text = format!(
        "cases: cases.yaml\nwork_dir: {:?}\nzwinger: {zwinger:?}\n\
         worker: {{provider: stub, model: small}}\njudge: {{provider: stub, model: large}}\n\
         max_requests: 10\nmax_tokens: 100000\ngithub_token_env: RE_TEST_NO_SUCH_VARIABLE\n",
        base.join("work")
    );
    std::fs::write(base.join("plan.yaml"), text).unwrap();
    let config = format!("provider:\n  - name: stub\n    url: {url}\n    model: small\n");
    std::fs::write(base.join("config.yaml"), config).unwrap();
    let config = re::exec::load_config(Some(&base.join("config.yaml"))).unwrap();
    (base.join("plan.yaml"), config)
}

fn world(tag: &str, url: &str) -> World {
    let base = std::env::temp_dir().join(format!("re-eval-{tag}-{}", std::process::id()));
    let (path, config) = plan(&base, url);
    let ready = load(&path, config, None)
        .unwrap()
        .with_github(&github(), "127.0.0.1");
    World { base, ready }
}

fn re_bin() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_re"))
}

#[tokio::test]
async fn a_whole_run_is_scored_and_the_judge_sees_only_diagnosis_and_fix() {
    let (url, seen) = models("agree");
    let w = world("whole", &url);
    let report = w.ready.run(re_bin()).await.unwrap();
    assert_eq!(report.stopped, None);
    let score = report.score.unwrap();
    assert_eq!((score.agreed, score.total, score.under_half), (2, 2, false));
    for r in &report.results {
        assert_eq!(r.diagnosis.status, Standing::Supported, "{r:?}");
        assert_eq!(r.verdict.as_ref().unwrap().model, "large");
    }
    assert_eq!(
        report.used.requests, 4,
        "a worker and a judge call per case"
    );
    let seen = seen.lock().unwrap();
    let judge: Vec<&String> = seen
        .iter()
        .filter(|r| r.contains("\"stream\":false"))
        .collect();
    assert_eq!(judge.len(), 2);
    let asked = PROMPT.lines().next().unwrap();
    for r in judge {
        assert!(r.contains("THE-DIAGNOSIS") && r.contains("THE-FIX"), "{r}");
        assert!(r.contains("the fixed line"), "{r}");
        assert!(!r.contains(asked) && !r.contains("step one"), "{r}");
    }
}

#[tokio::test]
async fn disagreement_on_a_small_set_is_under_half_but_does_not_retire() {
    let (url, _) = models("disagree");
    let w = world("retire", &url);
    let score = w.ready.run(re_bin()).await.unwrap().score.unwrap();
    assert_eq!(
        (score.agreed, score.under_half, score.retire),
        (0, true, false)
    );
}

#[tokio::test]
async fn a_quota_answer_ends_the_run_without_a_retry_or_a_score() {
    let (url, seen) = models("");
    let w = world("quota", &url);
    let report = w.ready.run(re_bin()).await.unwrap();
    assert!(report.stopped.unwrap().contains("HTTP 429"));
    assert_eq!(report.score, None);
    assert_eq!(report.results.len(), 1, "the second case never ran");
    assert_eq!(
        seen.lock().unwrap().len(),
        2,
        "one worker call, one judge call"
    );
}

#[test]
fn a_provider_elsewhere_needs_a_cap_and_an_approval() {
    let base = std::env::temp_dir().join(format!("re-eval-paid-{}", std::process::id()));
    let refused = |cap: &str, approved: Option<String>| {
        let (path, config) = plan(&base, "https://api.provider.invalid");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{text}{cap}")).unwrap();
        load(&path, config, approved).err().map(|e| e.to_string())
    };
    let cap = "max_cost: 0.5\nprices_file: prices.yaml\n";
    let ok = Some("decision 1".to_string());
    assert!(refused("", ok.clone()).unwrap().contains("--approved"));
    assert!(refused(cap, None).unwrap().contains("--approved"));
    assert_eq!(refused(cap, ok), None);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn a_chat_path_that_leaves_this_machine_is_refused() {
    let base = std::env::temp_dir().join(format!("re-eval-path-{}", std::process::id()));
    let (path, mut config) = plan(&base, "http://127.0.0.1:1");
    config.providers[0].chat_path = "@api.provider.invalid/v1".into();
    assert!(load(&path, config, None).is_err());
    let _ = std::fs::remove_dir_all(&base);
}

/// `world` with `extra` added to its plan; also what GitHub was asked.
fn world_with(tag: &str, url: &str, extra: &str) -> (World, Seen) {
    let base = std::env::temp_dir().join(format!("re-eval-{tag}-{}", std::process::id()));
    let (path, config) = plan(&base, url);
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, format!("{text}{extra}")).unwrap();
    let (hub, asked) = github_seen();
    let ready = load(&path, config, None)
        .unwrap()
        .with_github(&hub, "127.0.0.1");
    (World { base, ready }, asked)
}

#[tokio::test]
async fn saved_cases_are_scored_without_fetching_logs_or_fixes_again() {
    let (url, seen) = models("agree");
    let (w, asked) = world_with("saved", &url, "saved: saved\n");
    assert_eq!(w.ready.fetch().await.unwrap().len(), 2);
    assert!(seen.lock().unwrap().is_empty(), "a fetch asks no model");
    assert!(w.ready.fetch().await.is_err(), "saved cases are kept");
    asked.lock().unwrap().clear();

    let report = w.ready.run(re_bin()).await.unwrap();
    assert_eq!(report.stopped, None);
    assert_eq!(report.score.unwrap().agreed, 2);
    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 2, "the visibility, once a case");
    assert!(asked.iter().all(|r| r.starts_with("GET /repos/o/r HTTP")));
}

#[tokio::test]
async fn a_saved_file_for_another_case_stops_the_run_before_any_model() {
    let (url, seen) = models("agree");
    let (w, _) = world_with("swapped", &url, "saved: saved\n");
    w.ready.fetch().await.unwrap();
    let dir = w.base.join("saved");
    std::fs::copy(dir.join("run-2.json"), dir.join("run-1.json")).unwrap();
    let report = w.ready.run(re_bin()).await.unwrap();
    assert!(report.stopped.unwrap().contains("not the plan's case"));
    assert_eq!(report.score, None);
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_plans_deny_list_reaches_the_workers_profile() {
    let (url, _) = models("agree");
    let (w, _) = world_with("deny", &url, "deny: [/srv/re-test-secrets]\n");
    let report = w.ready.run(re_bin()).await.unwrap();
    assert_eq!(report.stopped, None);
    let profiles = profiles(&w.base.join("work"));
    assert_eq!(profiles.len(), 2);
    for p in profiles {
        let text = std::fs::read_to_string(p).unwrap();
        let deny = text.lines().find(|l| l.starts_with("deny_read:")).unwrap();
        assert!(deny.contains("\"/srv/re-test-secrets\""), "{deny}");
    }
}

fn profiles(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let path = e.path();
        if e.file_type().unwrap().is_dir() {
            out.extend(profiles(&path));
        } else if path.ends_with("profile.yaml") {
            out.push(path);
        }
    }
    out
}

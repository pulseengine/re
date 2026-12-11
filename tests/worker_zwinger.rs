//! A real worker: the real `re` binary under the real zwinger, its model behind the relay,
//! a stub model server scripting the tool calls. macOS only; needs zwinger:
//! `RE_TEST_ZWINGER=/path/to/zwinger cargo test --test worker_zwinger -- --include-ignored`

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use re::worker::relay::Upstream;
use re::worker::run::{Spec, Status, run};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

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

fn sse(delta: Value, finish: &str) -> String {
    let chunk = json!({"choices":[{"delta": delta, "finish_reason": finish}]});
    let usage = r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#;
    format!("data: {chunk}\n\ndata: {usage}\n\ndata: [DONE]\n\n")
}

fn call(name: &str, args: Value) -> String {
    let c = json!({"index":0,"id":"c1","type":"function",
        "function":{"name": name, "arguments": args.to_string()}});
    sse(json!({"tool_calls":[c]}), "tool_calls")
}

async fn read_body(sock: &mut tokio::net::TcpStream) -> String {
    let (mut buf, mut chunk) = (Vec::new(), [0u8; 8192]);
    loop {
        let n = sock.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            return String::new();
        }
        buf.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&buf).to_string();
        let Some(split) = text.find("\r\n\r\n") else {
            continue;
        };
        let len: usize = text[..split]
            .lines()
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().parse().unwrap())
            })
            .unwrap_or(0);
        if buf.len() >= split + 4 + len {
            return text[split + 4..].to_string();
        }
    }
}

/// Serves `script` one reply per request and records each request body.
async fn stub(script: Vec<String>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let body = read_body(&mut sock).await;
            let n = {
                let mut l = log.lock().unwrap();
                l.push(body);
                l.len() - 1
            };
            let reply = script.get(n).cloned().unwrap_or_default();
            let head =
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            let _ = sock.write_all(format!("{head}{reply}").as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });
    (url, seen)
}

fn setup(tag: &str, zwinger: PathBuf, url: String) -> Spec {
    let base = std::env::temp_dir().join(format!("re-wz-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let (repo, workers) = (base.join("repo"), base.join("workers"));
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&workers).unwrap();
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
    Spec {
        name: tag.into(),
        repo,
        base: "main".into(),
        workers_dir: workers,
        prompt: "make the change".into(),
        tools: vec!["write".into(), "bash".into()],
        max_steps: 6,
        max_tokens: None,
        timeout: Duration::from_secs(60),
        no_progress: Duration::from_secs(30),
        grace: Duration::from_secs(5),
        zwinger,
        re_bin: PathBuf::from(env!("CARGO_BIN_EXE_re")),
        upstream: Upstream {
            url,
            token: "provider-token-never-in-the-box".into(),
            model: "stub-model".into(),
            max_requests: 6,
        },
    }
}

#[tokio::test]
#[ignore = "needs zwinger: set RE_TEST_ZWINGER"]
async fn a_confined_worker_edits_its_worktree_and_nothing_else() {
    let Some(zw) = std::env::var_os("RE_TEST_ZWINGER") else {
        return;
    };
    let escape = "echo out > ../escaped.txt; echo in > inside.txt; cat ~/.ssh/config";
    let (url, seen) = stub(vec![
        call("write", json!({"path": "hello.txt", "content": "hi\n"})),
        call("bash", json!({"command": escape})),
        sse(json!({"content": "done"}), "stop"),
    ])
    .await;
    let spec = setup("real", PathBuf::from(zw), url);
    let r = run(&spec).await.unwrap();
    assert_eq!(r.status, Status::Done, "{r:?}");
    assert_eq!(r.forwarded, 3, "{r:?}");
    assert_eq!(sh(&spec.repo, &["show", "re-worker/real:hello.txt"]), "hi");
    assert_eq!(sh(&spec.repo, &["show", "re-worker/real:inside.txt"]), "in");
    assert!(
        !spec.workers_dir.join("escaped.txt").exists(),
        "the worker wrote outside its worktree"
    );
    let bodies = seen.lock().unwrap().clone();
    assert!(
        bodies.iter().all(|b| b.contains("\"stub-model\"")),
        "relay fixes the model"
    );
    let tool_result = &bodies[2];
    assert!(
        tool_result.contains("Operation not permitted") || tool_result.contains("No such file"),
        "the bash escape attempt reached the model as a failure: {tool_result}"
    );
}

/// Accepts connections and never answers.
async fn silent() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((sock, _)) = listener.accept().await {
            held.push(sock);
        }
    });
    url
}

#[tokio::test]
#[ignore = "needs zwinger: set RE_TEST_ZWINGER"]
async fn a_stop_reaches_re_through_zwinger_and_the_final_record_comes_back() {
    let Some(zw) = std::env::var_os("RE_TEST_ZWINGER") else {
        return;
    };
    let mut spec = setup("stop", PathBuf::from(zw), silent().await);
    spec.no_progress = Duration::from_secs(2);
    spec.grace = Duration::from_secs(5);
    let started = std::time::Instant::now();
    let r = run(&spec).await.unwrap();
    assert_eq!(r.status, Status::Incomplete, "{r:?}");
    assert_eq!(r.exit_code, Some(3), "{r:?}");
    assert!(r.stopped.is_some(), "{r:?}");
    assert!(r.error.is_none(), "stopped cleanly, not killed: {r:?}");
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "{:?}",
        started.elapsed()
    );
}

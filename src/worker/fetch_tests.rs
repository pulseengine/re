//! Tests for the log fetcher, against two local servers: GitHub's API and its log storage.

use super::*;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

type Seen = Arc<Mutex<Vec<String>>>;

/// A server that answers each request by its path and records the request heads.
async fn server(answer: impl Fn(&str, usize) -> String + Send + 'static) -> (u16, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Seen::default();
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut head = Vec::new();
            let mut chunk = [0u8; 4096];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                head.extend_from_slice(&chunk[..n]);
            }
            let head = String::from_utf8_lossy(&head).to_string();
            let path = head.split(' ').nth(1).unwrap_or("").to_string();
            let nth = {
                let mut seen = log.lock().unwrap();
                seen.push(head);
                seen.iter()
                    .filter(|h| h.split(' ').nth(1) == Some(&path))
                    .count()
            };
            let _ = sock.write_all(answer(&path, nth).as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });
    (port, seen)
}

fn ok(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    )
}

const EMPTY: &str = "Content-Length: 0\r\nConnection: close\r\n\r\n";
const PUBLIC: &str = r#"{"private":false,"visibility":"public"}"#;
const PRIVATE: &str = r#"{"private":true,"visibility":"private"}"#;
const RUN: &str =
    r#"{"run_attempt":2,"head_sha":"abc","status":"completed","conclusion":"failure"}"#;
const JOBS: &str = r#"{"total_count":2,"jobs":[
    {"id":1,"name":"fine","conclusion":"success","steps":[]},
    {"id":2,"name":"test /home/alice","conclusion":"failure","steps":[
        {"name":"Set up","conclusion":"success"},
        {"name":"Run /home/alice/tests","conclusion":"failure"}]}]}"#;
const MERGED: &str = r#"{"title":"fix /home/alice","body":"by bob@example.org","merged":true}"#;
const OPEN: &str = r#"{"title":"fix","body":null,"merged":false}"#;

struct World {
    source: Source,
    api: Seen,
    storage: Seen,
}

/// The API, whose nth answer about the repository is `visible(n)`, and a storage with `log`.
async fn world(visible: fn(usize) -> &'static str, log: &str) -> World {
    let log = log.to_string();
    let (storage_port, storage) = server(move |_, _| ok(&log)).await;
    let (port, api) = server(move |path, nth| match path {
        "/repos/o/r" => match visible(nth) {
            "" => format!("HTTP/1.1 404 Not Found\r\n{EMPTY}"),
            body => ok(body),
        },
        "/repos/o/r/actions/runs/7" => ok(RUN),
        "/repos/o/r/pulls/8" if nth == 1 => ok(MERGED),
        "/repos/o/r/pulls/8" => ok("+let dir = \"/home/alice/x\";\n"),
        "/repos/o/r/pulls/9" => ok(OPEN),
        "/repos/o/r/actions/runs/7/attempts/2/jobs?per_page=100&page=1" => ok(JOBS),
        "/repos/o/r/actions/jobs/2/logs" => format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{storage_port}/l?sig=SIGNED\r\n{EMPTY}"
        ),
        _ => format!("HTTP/1.1 500 No\r\n{EMPTY}"),
    })
    .await;
    let source = Source {
        api: format!("http://127.0.0.1:{port}"),
        token: "tok-en".into(),
        allow: vec!["o/r".into()],
        log_hosts: vec!["127.0.0.1".into()],
        max_log_bytes: 10_000,
        timeout: Duration::from_secs(10),
    };
    World {
        source,
        api,
        storage,
    }
}

#[tokio::test]
async fn a_failed_run_comes_back_scrubbed_and_bound_to_its_attempt() {
    let log = "\u{feff}2026-12-18T10:00:00.1234567Z mkdir '/home/al\x1b[31mice/x'\r\n\
               2026-12-18T10:00:01.0000000Z test a ... FAILED\n";
    let w = world(|_| PUBLIC, log).await;
    let got = fetch(&w.source, "o/r", 7).await.unwrap();
    assert_eq!((got.attempt, got.head_sha.as_str()), (2, "abc"));
    assert_eq!(got.jobs.len(), 1);
    assert_eq!(got.jobs[0].name, "test /home/<user>");
    assert_eq!(got.jobs[0].failing_steps, ["Run /home/<user>/tests"]);
    assert_eq!(
        got.jobs[0].log,
        "mkdir '/home/<user>/x'\ntest a ... FAILED\n"
    );
    assert_eq!(got.scrubbed.home_paths, 3);
}

#[tokio::test]
async fn a_fix_comes_back_scrubbed_and_only_when_it_was_merged() {
    let w = world(|_| PUBLIC, "").await;
    let fix = fix_pr(&w.source, "o/r", 8).await.unwrap();
    assert_eq!(fix.title, "fix /home/<user>");
    assert_eq!(fix.body, "by <email>");
    assert_eq!(fix.diff, "+let dir = \"/home/<user>/x\";\n");
    let e = fix_pr(&w.source, "o/r", 9).await.unwrap_err().to_string();
    assert!(e.contains("not merged"), "{e}");
}

#[tokio::test]
async fn the_token_goes_to_the_api_and_never_to_the_storage_host() {
    let w = world(|_| PUBLIC, "x").await;
    fetch(&w.source, "o/r", 7).await.unwrap();
    let api = w.api.lock().unwrap();
    assert!(api.iter().all(|h| h.contains("Bearer tok-en")), "{api:?}");
    let storage = w.storage.lock().unwrap();
    assert_eq!(storage.len(), 1);
    assert!(!storage[0].contains("tok-en"), "{storage:?}");
}

#[tokio::test]
async fn private_missing_and_unlisted_repositories_get_one_refusal() {
    let mut said = Vec::new();
    for (visible, repo) in [
        ((|_| PRIVATE) as fn(usize) -> &'static str, "o/r"),
        (|_| "", "o/r"),
        (|_| PUBLIC, "o/other"),
        (|_| PUBLIC, "o/r/../../x"),
    ] {
        let w = world(visible, "x").await;
        said.push(fetch(&w.source, repo, 7).await.unwrap_err().to_string());
        assert!(w.storage.lock().unwrap().is_empty());
    }
    assert!(said.iter().all(|s| *s == said[0]), "{said:?}");
}

#[tokio::test]
async fn a_repository_gone_private_before_the_download_is_refused() {
    let w = world(|nth| if nth == 1 { PUBLIC } else { PRIVATE }, "x").await;
    assert!(fetch(&w.source, "o/r", 7).await.is_err());
    let api = w.api.lock().unwrap();
    assert!(!api.iter().any(|h| h.contains("/logs")), "{api:?}");
}

#[tokio::test]
async fn logs_over_the_limit_are_refused_and_at_the_limit_pass() {
    let mut w = world(|_| PUBLIC, "12345").await;
    w.source.max_log_bytes = 5;
    assert_eq!(
        fetch(&w.source, "o/r", 7).await.unwrap().jobs[0].log,
        "12345"
    );
    w.source.max_log_bytes = 4;
    let e = format!("{:#}", fetch(&w.source, "o/r", 7).await.unwrap_err());
    assert!(e.contains("larger than the limit"), "{e}");
}

#[tokio::test]
async fn a_redirect_elsewhere_is_not_followed_and_its_url_is_not_told() {
    let mut w = world(|_| PUBLIC, "x").await;
    w.source.log_hosts = vec!["logs.example".into()];
    let e = format!("{:#}", fetch(&w.source, "o/r", 7).await.unwrap_err());
    assert!(!e.contains("SIGNED"), "{e}");
    assert!(w.storage.lock().unwrap().is_empty());
}

#[test]
fn terminal_codes_cannot_hide_or_split_a_token() {
    let id = format!("{}{}", "AKIA", "ABCDEFGH12345678");
    let (a, b) = id.split_at(9);
    for text in [
        format!("x\r{id}"),
        format!("\x1b(B{id}"),
        format!("{a}\x1b[1;31m{b}"),
        format!("{a}\x1b[>4;2m{b}"),
        format!("{a}\x1b]0;title\x07{b}"),
        format!("{a}\u{9b}1;31m{b}"),
        format!("{a}\u{9d}0;title\u{9c}{b}"),
        format!("{a}\x1bPdata\x1b\\{b}"),
        format!("{a}\u{200b}{b}"),
        format!("{a}\x1b\0[1\u{ad}m{b}"),
    ] {
        let out = scrub(&plain(&text)).0;
        assert!(out.ends_with("<credential>"), "{text:?} gave {out:?}");
    }
}

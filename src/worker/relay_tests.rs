use super::*;
use std::sync::Mutex;

/// A model server stand-in: records each request (head and body) and answers with a short SSE
/// stream.
async fn upstream() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            // The relay always sends Content-Length; read until the body is complete.
            loop {
                let n = sock.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                let done = text.find("\r\n\r\n").is_some_and(|i| {
                    let len = text[..i]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    buf.len() >= i + 4 + len
                });
                if n == 0 || done {
                    break;
                }
            }
            log.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&buf).to_string());
            let sse = "data: {\"x\":1}\n\ndata: [DONE]\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{sse}"
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });
    (url, seen)
}

fn up(url: String, token: &str, max_requests: u64) -> Upstream {
    Upstream {
        url,
        token: token.into(),
        model: "fixed-model".into(),
        max_requests,
    }
}

async fn send(port: u16, raw: &str) -> String {
    let mut sock = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    sock.write_all(raw.as_bytes()).await.unwrap();
    let mut out = String::new();
    sock.read_to_string(&mut out).await.unwrap();
    out
}

fn post(path: &str, extra_headers: &str, body: &str) -> String {
    format!(
        "POST {path} HTTP/1.1\r\nHost: x\r\n{extra_headers}Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

fn bearer(secret: &str) -> String {
    format!("Authorization: Bearer {secret}\r\n")
}

#[tokio::test]
async fn a_chat_request_is_forwarded_with_the_relays_token_model_and_nothing_else() {
    let (url, seen) = upstream().await;
    let relay = start(up(url, "tok-RELAY-7", 10)).await.unwrap();
    let headers = format!("{}X-Evil: 1\r\n", bearer(relay.secret()));
    let body = r#"{"model":"expensive-model","n":8,"messages":[]}"#;
    let out = send(relay.port, &post(CHAT_PATH, &headers, body)).await;
    assert!(out.starts_with("HTTP/1.1 200"), "{out}");
    assert!(
        out.contains("text/event-stream") && out.ends_with("data: [DONE]\n\n"),
        "{out}"
    );
    let req = seen.lock().unwrap()[0].clone();
    let lower = req.to_ascii_lowercase();
    assert!(lower.contains("authorization: bearer tok-relay-7"), "{req}");
    assert!(
        !lower.contains(relay.secret()) && !lower.contains("x-evil"),
        "{req}"
    );
    let sent: serde_json::Value =
        serde_json::from_str(req.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(sent["model"], "fixed-model");
    assert!(sent.get("n").is_none(), "{sent}");
    assert_eq!((relay.forwarded(), relay.refused()), (1, 0));
}

#[tokio::test]
async fn no_token_means_no_authorization_header_upstream() {
    let (url, seen) = upstream().await;
    let relay = start(up(url, "", 10)).await.unwrap();
    send(relay.port, &post(CHAT_PATH, &bearer(relay.secret()), "{}")).await;
    let req = seen.lock().unwrap()[0].to_ascii_lowercase();
    assert!(!req.contains("authorization"), "{req}");
}

#[tokio::test]
async fn a_request_without_the_relays_secret_is_refused_and_never_forwarded() {
    let (url, seen) = upstream().await;
    let relay = start(up(url, "t", 10)).await.unwrap();
    let wrong_same_len = "0".repeat(relay.secret().len());
    for headers in [
        String::new(),
        bearer("guess"),
        bearer(&wrong_same_len),
        format!("Authorization: Basic {}\r\n", relay.secret()),
        format!("{}{}", bearer(relay.secret()), bearer(relay.secret())),
    ] {
        let out = send(relay.port, &post(CHAT_PATH, &headers, "{}")).await;
        assert!(
            out.starts_with("HTTP/1.1 401") || out.starts_with("HTTP/1.1 400"),
            "{headers:?} -> {out}"
        );
    }
    assert!(
        seen.lock().unwrap().is_empty(),
        "nothing reached the model server"
    );
    assert_eq!((relay.forwarded(), relay.refused()), (0, 5));
}

#[tokio::test]
async fn two_relays_have_different_secrets() {
    let (url, _) = upstream().await;
    let (a, b) = (
        start(up(url.clone(), "", 1)).await.unwrap(),
        start(up(url, "", 1)).await.unwrap(),
    );
    assert_eq!(a.secret().len(), 32);
    assert_ne!(a.secret(), b.secret());
}

#[tokio::test]
async fn anything_but_a_chat_post_with_an_object_body_is_refused() {
    let (url, seen) = upstream().await;
    let relay = start(up(url, "t", 10)).await.unwrap();
    let auth = bearer(relay.secret());
    let cases = [
        (post("/v1/models", &auth, "{}"), "404"),
        (
            post("http://evil.example/v1/chat/completions", &auth, "{}"),
            "404",
        ),
        (format!("GET {CHAT_PATH} HTTP/1.1\r\n{auth}\r\n"), "405"),
        (
            format!(
                "POST {CHAT_PATH} HTTP/1.1\r\n{auth}Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
            ),
            "411",
        ),
        (format!("POST {CHAT_PATH} HTTP/1.1\r\n{auth}\r\n"), "411"),
        (
            format!(
                "POST {CHAT_PATH} HTTP/1.1\r\n{auth}Content-Length: {}\r\n\r\n",
                MAX_BODY + 1
            ),
            "413",
        ),
        (post(CHAT_PATH, &auth, "[1,2]"), "400"),
        (post(CHAT_PATH, &auth, "not json"), "400"),
    ];
    for (raw, status) in &cases {
        let out = send(relay.port, raw).await;
        assert!(
            out.starts_with(&format!("HTTP/1.1 {status}")),
            "{raw:?} -> {out}"
        );
    }
    assert!(
        seen.lock().unwrap().is_empty(),
        "nothing reached the model server"
    );
    assert_eq!(
        (relay.forwarded(), relay.refused()),
        (0, cases.len() as u64)
    );
}

#[tokio::test]
async fn at_most_max_requests_are_forwarded() {
    let (url, seen) = upstream().await;
    let relay = start(up(url, "t", 2)).await.unwrap();
    let raw = post(CHAT_PATH, &bearer(relay.secret()), "{}");
    for _ in 0..2 {
        assert!(send(relay.port, &raw).await.starts_with("HTTP/1.1 200"));
    }
    let out = send(relay.port, &raw).await;
    assert!(out.starts_with("HTTP/1.1 429"), "{out}");
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert_eq!((relay.forwarded(), relay.refused()), (2, 1));
}

#[tokio::test]
async fn an_unreachable_upstream_is_a_generic_502() {
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/v1/chat/completions?key=SECRET-IN-URL",
        closed.local_addr().unwrap()
    );
    drop(closed);
    let relay = start(up(url, "t", 10)).await.unwrap();
    let out = send(relay.port, &post(CHAT_PATH, &bearer(relay.secret()), "{}")).await;
    assert!(out.starts_with("HTTP/1.1 502"), "{out}");
    assert!(out.ends_with("relay: upstream unavailable\n"), "{out}");
    assert!(
        !out.contains("SECRET-IN-URL") && !out.contains("127.0.0.1"),
        "{out}"
    );
}

#[test]
fn a_head_is_judged_by_method_path_one_length_and_one_authorization() {
    let ok = format!("POST {CHAT_PATH} HTTP/1.1\r\nContent-Length: 2\r\nAuthorization: Bearer s");
    assert_eq!(check_head(&ok), Ok((2, Some("Bearer s".into()))));
    let twice = format!("POST {CHAT_PATH} HTTP/1.1\r\nContent-Length: 2\r\ncontent-length: 3");
    assert_eq!(check_head(&twice), Err(400));
    let junk = format!("POST {CHAT_PATH} HTTP/1.1\r\nno colon here");
    assert_eq!(check_head(&junk), Err(400));
    let neg = format!("POST {CHAT_PATH} HTTP/1.1\r\nContent-Length: -1");
    assert_eq!(check_head(&neg), Err(400));
    let at_cap = format!("POST {CHAT_PATH} HTTP/1.1\r\nContent-Length: {MAX_BODY}");
    assert_eq!(check_head(&at_cap), Ok((MAX_BODY, None)));
}

#[test]
fn secrets_compare_equal_only_when_identical() {
    assert!(same_secret("abc", "abc"));
    assert!(!same_secret("abd", "abc"));
    assert!(!same_secret("ab", "abc"));
    assert!(!same_secret("", "abc"));
}

#[tokio::test]
async fn an_oversized_head_is_refused() {
    let (url, _) = upstream().await;
    let relay = start(up(url, "", 10)).await.unwrap();
    let raw = format!(
        "POST {CHAT_PATH} HTTP/1.1\r\nX: {}\r\n",
        "a".repeat(MAX_HEAD + 10)
    );
    let out = send(relay.port, &raw).await;
    assert!(out.starts_with("HTTP/1.1 431"), "{out}");
}

#[tokio::test]
async fn the_body_is_read_to_its_length_across_reads() {
    let body = "x".repeat(20_000);
    let raw = post(CHAT_PATH, "", &body);
    let mut reader = std::io::Cursor::new(raw.into_bytes());
    let got = read_request(&mut reader).await.unwrap();
    assert_eq!(got.body.len(), 20_000);
}

#[test]
fn secrets_that_differ_in_two_places_the_same_way_still_differ() {
    assert!(!same_secret("ab", "ba"));
}

#[test]
fn transfer_encoding_is_refused_even_beside_a_length() {
    let head =
        format!("POST {CHAT_PATH} HTTP/1.1\r\nTransfer-Encoding: chunked\r\nContent-Length: 5");
    assert_eq!(check_head(&head), Err(411));
}

#[test]
fn the_body_limit_is_eight_mib() {
    let at = |n: usize| check_head(&format!("POST {CHAT_PATH} HTTP/1.1\r\nContent-Length: {n}"));
    assert_eq!(at(8 << 20), Ok((8 << 20, None)));
    assert_eq!(at((8 << 20) + 1), Err(413));
}

#[tokio::test]
async fn a_twelve_kib_head_is_still_accepted() {
    let (url, seen) = upstream().await;
    let relay = start(up(url, "", 10)).await.unwrap();
    let headers = format!(
        "{}X-Pad: {}\r\n",
        bearer(relay.secret()),
        "a".repeat(12 << 10)
    );
    let out = send(relay.port, &post(CHAT_PATH, &headers, "{}")).await;
    assert!(
        out.starts_with("HTTP/1.1 200"),
        "{}",
        &out[..out.len().min(80)]
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn dropping_the_relay_closes_its_port() {
    let (url, _) = upstream().await;
    let relay = start(up(url, "", 10)).await.unwrap();
    let port = relay.port;
    drop(relay);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
}

use super::*;
use std::sync::Mutex;

/// A model server stand-in: records each request head and answers with a short SSE stream.
async fn upstream() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let heads = Arc::new(Mutex::new(Vec::new()));
    let seen = heads.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            seen.lock()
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
    (url, heads)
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

#[tokio::test]
async fn a_chat_request_is_forwarded_with_the_relays_token_only() {
    let (url, heads) = upstream().await;
    let relay = start(Upstream {
        url,
        token: "tok-RELAY-7".into(),
    })
    .await
    .unwrap();
    let raw = post(
        CHAT_PATH,
        "Authorization: Bearer from-the-worker\r\nX-Evil: 1\r\n",
        "{}",
    );
    let out = send(relay.port, &raw).await;
    assert!(out.starts_with("HTTP/1.1 200"), "{out}");
    assert!(
        out.contains("text/event-stream") && out.ends_with("data: [DONE]\n\n"),
        "{out}"
    );
    let head = heads.lock().unwrap()[0].to_ascii_lowercase();
    assert!(head.contains("authorization: bearer tok-relay-7"), "{head}");
    assert!(
        !head.contains("from-the-worker") && !head.contains("x-evil"),
        "{head}"
    );
    assert_eq!((relay.forwarded(), relay.refused()), (1, 0));
}

#[tokio::test]
async fn no_token_means_no_authorization_header() {
    let (url, heads) = upstream().await;
    let relay = start(Upstream {
        url,
        token: String::new(),
    })
    .await
    .unwrap();
    send(relay.port, &post(CHAT_PATH, "", "{}")).await;
    let head = heads.lock().unwrap()[0].to_ascii_lowercase();
    assert!(!head.contains("authorization"), "{head}");
}

#[tokio::test]
async fn anything_but_a_chat_post_is_refused_and_never_forwarded() {
    let (url, heads) = upstream().await;
    let relay = start(Upstream {
        url,
        token: "t".into(),
    })
    .await
    .unwrap();
    let cases = [
        (post("/v1/models", "", "{}"), "404"),
        (
            post("http://evil.example/v1/chat/completions", "", "{}"),
            "404",
        ),
        (
            format!("GET {CHAT_PATH} HTTP/1.1\r\nHost: x\r\n\r\n"),
            "405",
        ),
        (
            format!("POST {CHAT_PATH} HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"),
            "411",
        ),
        (
            format!("POST {CHAT_PATH} HTTP/1.1\r\nHost: x\r\n\r\n"),
            "411",
        ),
        (
            format!(
                "POST {CHAT_PATH} HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
                MAX_BODY + 1
            ),
            "413",
        ),
    ];
    for (raw, status) in &cases {
        let out = send(relay.port, raw).await;
        assert!(
            out.starts_with(&format!("HTTP/1.1 {status}")),
            "{raw:?} -> {out}"
        );
    }
    assert!(
        heads.lock().unwrap().is_empty(),
        "nothing reached the model server"
    );
    assert_eq!(
        (relay.forwarded(), relay.refused()),
        (0, cases.len() as u64)
    );
}

#[test]
fn a_head_is_judged_by_method_path_and_one_known_length() {
    let ok = format!("POST {CHAT_PATH} HTTP/1.1\r\nContent-Length: 2");
    assert_eq!(check_head(&ok), Ok(2));
    let twice = format!("POST {CHAT_PATH} HTTP/1.1\r\nContent-Length: 2\r\ncontent-length: 3");
    assert_eq!(check_head(&twice), Err(400));
    let junk = format!("POST {CHAT_PATH} HTTP/1.1\r\nno colon here");
    assert_eq!(check_head(&junk), Err(400));
    let neg = format!("POST {CHAT_PATH} HTTP/1.1\r\nContent-Length: -1");
    assert_eq!(check_head(&neg), Err(400));
    let at_cap = format!("POST {CHAT_PATH} HTTP/1.1\r\nContent-Length: {MAX_BODY}");
    assert_eq!(check_head(&at_cap), Ok(MAX_BODY));
}

#[tokio::test]
async fn an_oversized_head_is_refused() {
    let (url, _) = upstream().await;
    let relay = start(Upstream {
        url,
        token: String::new(),
    })
    .await
    .unwrap();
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
    assert_eq!(got.len(), 20_000);
}

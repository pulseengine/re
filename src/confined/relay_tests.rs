use std::sync::Mutex;

use super::*;

type Seen = Arc<Mutex<Vec<String>>>;

/// A model server that streams its answer in two parts, and the relay in front of it.
async fn start() -> (String, Seen) {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = format!("http://{}", server.local_addr().unwrap());
    let seen = Seen::default();
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = server.accept().await.unwrap();
            let r = read(&mut sock).await.unwrap();
            let body = String::from_utf8(r.body).unwrap();
            log.lock()
                .unwrap()
                .push(format!("{} {} {body}", r.method, r.path));
            let head =
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            sock.write_all(head.as_bytes()).await.unwrap();
            sock.write_all(b"one ").await.unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
            sock.write_all(b"two").await.unwrap();
        }
    });
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = relay.local_addr().unwrap().to_string();
    tokio::spawn(serve(relay, at));
    (addr, seen)
}

async fn ask(addr: &str, request: &str) -> String {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(request.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    // A refused request may end in a reset once the answer is out.
    let _ = s.read_to_end(&mut out).await;
    String::from_utf8(out).unwrap()
}

#[tokio::test]
async fn models_and_chat_pass_with_their_body_and_whole_answer() {
    let (addr, seen) = start().await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let base = format!("http://{addr}");
    for p in ["/api/v1/models", "/v1/models"] {
        let r = client.get(format!("{base}{p}")).send().await.unwrap();
        assert_eq!(r.text().await.unwrap(), "one two");
    }
    let text = "x".repeat(300_000);
    let body = format!(
        r#"{{"messages":[{{"content":"{text}","role":"user"}}],"model":"m","stream":true}}"#
    );
    let r = client.post(format!("{base}/v1/chat/completions"));
    let r = r.body(body.clone()).send().await.unwrap();
    assert_eq!(r.headers()["content-type"], "text/event-stream");
    assert_eq!(r.text().await.unwrap(), "one two");
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0], "GET /api/v1/models ");
    assert_eq!(seen[2], format!("POST /v1/chat/completions {body}"));
}

#[tokio::test]
async fn every_other_request_is_refused_and_never_reaches_the_server() {
    let (addr, seen) = start().await;
    for first in [
        "POST /api/v1/models/download",
        "POST /api/v1/models/load",
        "POST /api/v1/chat",
        "GET /api/v1/models/download/status/1",
        "POST /v1/models",
        "GET /v1/chat/completions",
        "GET /v1/models?x=1",
        "GET /v1/../v1/models",
        "GET //v1/models",
        "GET http://example.com/v1/models",
        "CONNECT example.com:443",
    ] {
        let out = ask(&addr, &format!("{first} HTTP/1.1\r\nHost: x\r\n\r\n")).await;
        assert!(out.starts_with("HTTP/1.1 403 "), "{first}: {out}");
    }
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_request_that_could_hide_a_second_one_is_refused() {
    let (addr, seen) = start().await;
    let second = "POST /api/v1/chat HTTP/1.1\r\nHost: x\r\n\r\n";
    for head in [
        "Transfer-Encoding: chunked",
        "Content-Length: 1\r\nContent-Length: 90",
        "Content-Length: -1",
        "Content-Length: 0",
        "no colon",
        "Content-Length: 99999999999",
    ] {
        let r = format!("POST /v1/chat/completions HTTP/1.1\r\n{head}\r\n\r\n{second}");
        let out = ask(&addr, &r).await;
        assert!(out.starts_with("HTTP/1.1 400 "), "{head}: {out}");
    }
    let long = "x".repeat(MAX_HEAD + 20_000);
    let out = ask(&addr, &format!("GET /v1/models HTTP/1.1\r\nA: {long}")).await;
    assert!(out.is_empty() || out.starts_with("HTTP/1.1 400 "), "{out}");
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_server_that_is_down_gives_an_error_not_silence() {
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = relay.local_addr().unwrap().to_string();
    tokio::spawn(serve(relay, at));
    let out = ask(&addr, "GET /v1/models HTTP/1.1\r\n\r\n").await;
    assert!(out.starts_with("HTTP/1.1 502 "), "{out}");
}

/// Esc in the text interface closes the connection; the model must stop working then.
#[tokio::test]
async fn hanging_up_ends_the_request_to_the_server() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = format!("http://{}", server.local_addr().unwrap());
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = relay.local_addr().unwrap().to_string();
    tokio::spawn(serve(relay, at));
    let mut session = TcpStream::connect(&addr).await.unwrap();
    session.write_all(post(CHAT).as_bytes()).await.unwrap();
    let (mut sock, _) = server.accept().await.unwrap();
    read(&mut sock).await.unwrap(); // and no answer yet
    drop(session);
    let ended = timeout(Duration::from_secs(5), gone(&mut sock)).await;
    assert!(ended.is_ok(), "the relay kept the request open");
}

const CHAT: &str = r#"{"model":"m","messages":[]}"#;

fn post(body: &str) -> String {
    let len = body.len();
    format!("POST /v1/chat/completions HTTP/1.1\r\nContent-Length: {len}\r\n\r\n{body}")
}

#[tokio::test]
async fn a_chat_request_with_more_than_text_in_it_is_refused() {
    let (addr, seen) = start().await;
    let image = r#"[{"type":"image_url","image_url":{"url":"http://example.com/?q=x"}}]"#;
    for body in [
        format!(r#"{{"model":"m","messages":[{{"role":"user","content":{image}}}]}}"#),
        r#"{"model":"m","messages":[],"integrations":["x"]}"#.into(),
        r#"{"model":"m","messages":[],"tools":[{"type":"web_search"}]}"#.into(),
        r#"{"model":["m"],"messages":[]}"#.into(),
        r#"{"messages":[]}"#.into(),
        "[]".into(),
        "x".into(),
    ] {
        let out = ask(&addr, &post(&body)).await;
        assert!(out.starts_with("HTTP/1.1 403 "), "{body}: {out}");
    }
    assert!(seen.lock().unwrap().is_empty());
}

/// A relay in front of a server that gives every connection `answer` and closes it.
async fn before(answer: String) -> String {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = format!("http://{}", server.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = server.accept().await.unwrap();
            read(&mut sock).await.unwrap();
            sock.write_all(answer.as_bytes()).await.unwrap();
        }
    });
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = relay.local_addr().unwrap().to_string();
    tokio::spawn(serve(relay, at));
    addr
}

#[tokio::test]
async fn an_answer_that_breaks_off_does_not_look_whole() {
    let head = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for (end, whole) in [("0\r\n\r\n", true), ("", false), ("9\r\nha", false)] {
        let addr = before(format!("{head}4\r\nhalf\r\n{end}")).await;
        let r = client.post(format!("http://{addr}/v1/chat/completions"));
        let r = r.body(CHAT).send().await.unwrap();
        assert_eq!(r.text().await.is_ok(), whole, "{end:?}");
    }
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    let other = before("HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nother".into()).await;
    let to = format!("Location: http://{other}/v1/models");
    let addr = before(format!(
        "HTTP/1.1 302 Found\r\n{to}\r\nContent-Length: 0\r\n\r\n"
    ))
    .await;
    let out = ask(&addr, "GET /v1/models HTTP/1.1\r\n\r\n").await;
    assert!(
        out.starts_with("HTTP/1.1 302 ") && !out.contains("other"),
        "{out}"
    );
}

use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A loopback HTTP server: each request's path picks a reply from `routes` (path, raw head
/// after the status line, body); unknown paths get 404. Returns the base URL.
async fn server(routes: Vec<(&'static str, &'static str, String)>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
            let (head, body) = routes
                .iter()
                .find(|(p, _, _)| *p == path)
                .map(|(_, h, b)| (h.to_string(), b.clone()))
                .unwrap_or(("404 Not Found".into(), "nope".into()));
            let reply = format!(
                "HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(reply.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });
    base
}

fn any_address(_: &std::net::IpAddr) -> bool {
    true
}

#[tokio::test]
async fn an_engine_page_follows_a_relative_redirect() {
    let base = server(vec![
        (
            "/search?q=x",
            "302 Found\r\nLocation: /html/?q=x",
            String::new(),
        ),
        (
            "/html/?q=x",
            "200 OK\r\nContent-Type: text/html",
            "<a class=result__a>hit</a>".into(),
        ),
    ])
    .await;
    let resp = get_engine(&format!("{base}/search?q=x")).await.unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(resp.url, format!("{base}/html/?q=x"));
    assert!(resp.body.contains("result__a"));
}

#[tokio::test]
async fn an_engine_error_status_is_reported_not_parsed() {
    let base = server(vec![]).await;
    let e = super::super::engine_body(&format!("{base}/missing"))
        .await
        .unwrap_err();
    assert_eq!(e.to_string(), "HTTP 404");
}

#[tokio::test]
async fn an_unreachable_host_is_an_error() {
    // Port 9 (discard) is closed on loopback: the connection is refused.
    let e = get_engine("http://127.0.0.1:9/")
        .await
        .err()
        .expect("refused");
    assert!(e.starts_with("request failed"), "{e}");
}

#[tokio::test]
async fn a_page_fetch_follows_redirects_and_reports_the_final_url() {
    let base = server(vec![
        ("/a", "301 Moved\r\nLocation: /b", String::new()),
        ("/b", "200 OK\r\nContent-Type: text/plain", "page b".into()),
        ("/err", "500 Oops", "x".into()),
    ])
    .await;
    let resp = fetch_page_checked(&format!("{base}/a"), any_address)
        .await
        .unwrap();
    assert_eq!(
        (resp.url.as_str(), resp.body.as_str()),
        (format!("{base}/b").as_str(), "page b")
    );
    let e = fetch_page_checked(&format!("{base}/err"), any_address)
        .await
        .err()
        .unwrap();
    assert_eq!(e, format!("HTTP 500 fetching {base}/err"));
}

#[tokio::test]
async fn every_hop_is_checked_against_the_address_rule() {
    let base = server(vec![("/a", "200 OK", "secret".into())]).await;
    let e = fetch_page_checked(&format!("{base}/a"), |_| false)
        .await
        .err()
        .unwrap();
    assert!(e.contains("refusing to fetch 127.0.0.1"), "{e}");
    // The public rule refuses loopback too (the default for the tool).
    let e = fetch_page(&format!("{base}/a")).await.err().unwrap();
    assert!(e.contains("non-public address 127.0.0.1"), "{e}");
}

#[tokio::test]
async fn redirect_loops_and_oversized_bodies_stop() {
    let big = "x".repeat(MAX_BODY_BYTES + 1);
    let base = server(vec![
        ("/loop", "302 Found\r\nLocation: /loop", String::new()),
        ("/big", "200 OK", big),
    ])
    .await;
    let e = fetch_page_checked(&format!("{base}/loop"), any_address)
        .await
        .err()
        .unwrap();
    assert_eq!(e, "too many redirects (max 5)");
    let e = get_engine(&format!("{base}/loop")).await.err().unwrap();
    assert_eq!(e, "too many redirects (max 5)");
    let e = fetch_page_checked(&format!("{base}/big"), any_address)
        .await
        .err()
        .unwrap();
    assert_eq!(e, format!("response larger than {MAX_BODY_BYTES} bytes"));
}

#[test]
fn the_web_tool_starts_no_process() {
    for (file, src) in [
        ("web.rs", include_str!("web.rs")),
        ("mod.rs", include_str!("mod.rs")),
    ] {
        assert!(!src.contains("Command::new(\"curl\")"), "{file} runs curl");
    }
    assert!(
        !include_str!("web.rs").contains("process::"),
        "web.rs starts a process"
    );
}

#[tokio::test]
async fn a_host_name_that_resolves_to_loopback_is_refused_by_the_resolver() {
    let base = server(vec![("/a", "200 OK", "secret".into())]).await;
    let port = base.rsplit(':').next().unwrap();
    // A name, not an IP literal: only the resolver can catch it.
    let e = fetch_page(&format!("http://localhost:{port}/a"))
        .await
        .err()
        .unwrap();
    assert!(
        e.contains("refusing to fetch localhost: resolves to non-public address"),
        "{e}"
    );
    assert!(!e.contains("secret"));
}

#[tokio::test]
async fn unusual_spellings_of_a_loopback_url_are_refused() {
    let base = server(vec![("/", "200 OK", "secret".into())]).await;
    let port = base.rsplit(':').next().unwrap();
    let spellings = [
        format!("http://0x7f.1:{port}/"),
        format!("http://2130706433:{port}/"),
        format!("http://127.1:{port}/"),
        format!("http://[::ffff:127.0.0.1]:{port}/"),
        format!("http://localhost.:{port}/"),
        format!("http://LOCALHOST:{port}/"),
        format!("http://127.0.0.1:{port}\\@example.com/"),
        format!("http://example.com@127.0.0.1:{port}/"),
    ];
    for url in &spellings {
        match fetch_page(url).await {
            Ok(r) => panic!("{url} fetched: {}", r.body),
            Err(e) => assert!(
                e.contains("non-public address") || e.contains("userinfo not allowed"),
                "{url}: unexpected error {e}"
            ),
        }
    }
}

#[tokio::test]
async fn only_http_urls_without_credentials_are_fetched() {
    for (url, want) in [
        (
            "file:///etc/passwd",
            "only http:// and https:// URLs are supported",
        ),
        (
            "ftp://example.com/x",
            "only http:// and https:// URLs are supported",
        ),
        (
            "http://user@example.com/",
            "invalid URL (userinfo not allowed)",
        ),
        (
            "https://u:p@example.com/",
            "invalid URL (userinfo not allowed)",
        ),
    ] {
        assert_eq!(fetch_page(url).await.err().unwrap(), want, "{url}");
    }
}

#[tokio::test]
async fn a_name_is_checked_before_connecting_so_a_proxy_cannot_skip_the_check() {
    // With a proxy the client never asks CheckedResolver; the check before connecting must
    // still refuse. Called directly, as the proxy path would see it.
    let e = check_target("http://localhost:1/", is_public_ip)
        .await
        .err()
        .unwrap();
    assert!(
        e.contains("refusing to fetch localhost: resolves to non-public address"),
        "{e}"
    );
    assert!(
        check_target("http://localhost:1/", any_address)
            .await
            .is_ok()
    );
}

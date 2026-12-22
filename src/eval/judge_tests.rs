use super::*;

fn chat(content: &str) -> String {
    json!({"choices": [{"message": {"content": content}}]}).to_string()
}

#[test]
fn a_verdict_is_read_with_and_without_a_fence() {
    let plain = r#"{"verdict": "agree", "reason": "same cause"}"#;
    for text in [plain.to_string(), format!("```json\n{plain}\n```")] {
        assert_eq!(parse(&chat(&text)).unwrap().verdict, Agreement::Agree);
    }
}

#[test]
fn anything_but_a_verdict_is_an_error() {
    for text in ["I agree.", r#"{"verdict": "maybe", "reason": "x"}"#, ""] {
        assert!(parse(&chat(text)).is_err(), "{text}");
    }
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let there = url.clone();
    let server = tokio::spawn(async move {
        let mut asked = 0;
        while let Ok(Ok((mut sock, _))) =
            tokio::time::timeout(Duration::from_millis(500), listener.accept()).await
        {
            asked += 1;
            let _ = sock.read(&mut [0u8; 8192]).await;
            let head = format!(
                "HTTP/1.1 307 Go\r\nLocation: {there}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = sock.write_all(head.as_bytes()).await;
        }
        asked
    });
    let mut judge = Judge {
        url,
        token: String::new(),
        model: "m".into(),
        timeout: Duration::from_secs(5),
        max_tokens: 100_000,
        meter: None,
        sent: false,
    };
    let fix = FixPr {
        title: "t".into(),
        body: String::new(),
        diff: String::new(),
    };
    let e = judge.ask("d", &fix).await.unwrap_err().to_string();
    assert!(e.contains("HTTP 307"), "{e}");
    assert_eq!(server.await.unwrap(), 1);
}

#[tokio::test]
async fn a_request_that_could_pass_the_limits_is_not_sent() {
    let price = crate::worker::meter::Price {
        input_per_mtok: 10.0,
        output_per_mtok: 10.0,
    };
    let fix = FixPr {
        title: "t".into(),
        body: String::new(),
        diff: "x".repeat(40_000),
    };
    // Up to 40 000 prompt tokens, one a byte, and 2 000 for the answer: 0.42 at this price.
    for (cap, max_tokens) in [(0.3, 1_000_000), (1.0, 30_000)] {
        let mut judge = Judge {
            url: "http://127.0.0.1:9/never".into(),
            token: String::new(),
            model: "m".into(),
            timeout: Duration::from_secs(5),
            max_tokens,
            meter: Some(Meter::new(price, cap).unwrap()),
            sent: false,
        };
        let e = judge.ask("d", &fix).await.unwrap_err().to_string();
        assert!(e.contains("what the eval has left"), "{e}");
        assert!(!judge.sent);
        assert_eq!(judge.meter.unwrap().spent_micro, 0);
    }
}

use super::*;
use serde_json::json;

#[test]
fn messages_round_trip_as_one_line_each() {
    let req = WorkerMsg::Request {
        v: VERSION,
        id: 1,
        body: json!({"model": "relay", "messages": []}),
    };
    let line = serde_json::to_string(&req).unwrap();
    assert!(!line.contains('\n'));
    assert_eq!(parse::<WorkerMsg>(line.as_bytes()).unwrap(), req);
    let resp = ParentMsg::Response {
        v: VERSION,
        id: 1,
        status: 200,
        body: "data: {}\n\ndata: [DONE]\n\n".into(),
    };
    let line = serde_json::to_string(&resp).unwrap();
    assert!(!line.contains('\n'), "newlines in the body are escaped");
    assert_eq!(parse::<ParentMsg>(line.as_bytes()).unwrap(), resp);
}

#[test]
fn unknown_fields_types_and_versions_are_refused() {
    for bad in [
        r#"{"type":"request","v":1,"id":1,"body":{},"extra":1}"#,
        r#"{"type":"request","v":2,"id":1,"body":{}}"#,
        r#"{"type":"request","v":1,"body":{}}"#,
        r#"{"type":"shell","v":1,"cmd":"ls"}"#,
        r#"{"type":"final","v":1,"record":{},"also":"x"}"#,
        r#"[1,2]"#,
        r#"not json"#,
    ] {
        assert!(parse::<WorkerMsg>(bad.as_bytes()).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn a_line_is_read_up_to_its_limit_and_no_further() {
    let mut ok = &b"abc\nrest"[..];
    assert_eq!(read_line(&mut ok, 3).await.unwrap(), Some(b"abc".to_vec()));
    let mut long = &b"abcd\n"[..];
    let e = read_line(&mut long, 3).await.unwrap_err();
    assert!(e.to_string().contains("longer than 3"), "{e}");
    let mut cut = &b"ab"[..];
    let e = read_line(&mut cut, 3).await.unwrap_err();
    assert!(e.to_string().contains("ended inside"), "{e}");
    let mut empty = &b""[..];
    assert_eq!(read_line(&mut empty, 3).await.unwrap(), None);
}

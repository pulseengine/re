use super::*;

const LOCAL: [&str; 2] = ["/work/project-x", "/srv/home-of-r"];

#[test]
fn ordinary_queries_pass() {
    for q in [
        "rust reqwest dns resolver example",
        "tokio 1.48 changelog",
        "error E0502 cannot borrow as mutable",
        "2026-12-11 release notes",
        "what is sk-learn",
        "html5gum naive_next_state noframes",
        "ISO-26262 ASIL-D requirements",
    ] {
        assert_eq!(refusal(q, &LOCAL), None, "{q}");
    }
}

#[test]
fn secrets_and_paths_are_refused() {
    let cases = [
        ("sk-proj-a1B2c3D4e5F6g7H8i9J0", "access token"),
        (
            "deploy ghp_0123456789abcdefABCDEF0123456789abcd",
            "access token",
        ),
        ("glpat-xxxxxxxxxxxxxxxxxxxx", "access token"),
        ("AKIAIOSFODNN7EXAMPLE aws", "access token"),
        ("3f9a1c0e8b7d6a5f4e3d2c1b0a9f8e7d", "random-looking"),
        (
            "canary 7d2e9b41-c0a8-4f6e-9d1a-55e3b0c7f219",
            "random-looking",
        ),
        (
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJlLXZhbHVl",
            "JWT",
        ),
        ("-----BEGIN OPENSSH PRIVATE KEY-----", "key block"),
        ("cat /Users/someone/.ssh/id_ed25519", "home directory"),
        ("~/.config/app/token", "home directory"),
        ("build fails in /work/project-x/src", "local path"),
    ];
    for (q, want) in cases {
        let r = refusal(q, &LOCAL).unwrap_or_else(|| panic!("passed: {q}"));
        assert!(r.contains(want), "{q}: {r}");
    }
}

#[test]
fn length_is_capped() {
    let long = "word ".repeat(41);
    assert!(refusal(&long, &LOCAL).unwrap().contains("at most 200"));
    assert_eq!(refusal(&"word ".repeat(40), &LOCAL), None);
}

#[test]
fn a_refusal_does_not_echo_the_local_path() {
    let r = refusal("see /work/project-x", &LOCAL).unwrap();
    assert!(!r.contains("/work"), "{r}");
}

#[test]
fn the_log_keeps_order_and_reasons() {
    let log = WebLog::default();
    log.record("query", "a", None);
    log.record("fetch", "https://x.example/", Some("not seen"));
    let e = log.entries();
    assert_eq!(e[0], json!({ "kind": "query", "text": "a", "sent": true }));
    assert_eq!(e[1]["refused"], "not seen");
    assert_eq!(e[1]["sent"], false);
}

/// From the review of 710c3ef: a secret wrapped in punctuation the old word split kept.
#[test]
fn wrapping_does_not_hide_a_secret() {
    let cases = [
        ("key:CANARY-9f3b2c1d7e6a5f4b3c2d1e0f", "random-looking"),
        ("(sk-proj-a1B2c3D4e5F6g7H8i9J0)", "access token"),
        ("token=ghp_0123456789abcdefABCDEF0123", "access token"),
        (
            "auth [eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJlLXZhbHVl]",
            "JWT",
        ),
        ("x|3f9a1c0e8b7d6a5f4e3d2c1b0a9f8e7d|y", "random-looking"),
        ("<AKIAIOSFODNN7EXAMPLE>", "access token"),
    ];
    for (q, want) in cases {
        let r = refusal(q, &LOCAL).unwrap_or_else(|| panic!("passed: {q}"));
        assert!(r.contains(want), "{q}: {r}");
    }
}

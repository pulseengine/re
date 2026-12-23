use super::*;

const KEY: &str = "made-up-key-4715";

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("re-hosted-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn key(at: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(at.join("key"), format!("{KEY}\n")).unwrap();
    std::fs::set_permissions(at.join("key"), std::fs::Permissions::from_mode(mode)).unwrap();
}

/// EUR 1 per million tokens in, 2 out; one session may cost EUR 0.10.
fn config() -> Config {
    toml::from_str(
        r#"
[[provider]]
name = "p"
url = "https://api.example.com"
model = "big"
token_file = "~/key"
top_k = false
reasoning_effort = false
[confined]
provider = "p"
input_per_mtok = 1.0
output_per_mtok = 2.0
max_cost = 0.1
"#,
    )
    .unwrap()
}

fn hosted(at: &Path, cfg: &Config) -> Result<Option<Hosted>> {
    open(cfg, at, at)
}

fn ready(name: &str) -> (PathBuf, Arc<Hosted>) {
    let d = tmp(name);
    key(&d, 0o600);
    let h = hosted(&d, &config()).unwrap().unwrap();
    (d, Arc::new(h))
}

fn body(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}

fn small() -> Map<String, Value> {
    body(serde_json::json!({"model": "x", "messages": [], "stream": true}))
}

#[test]
fn only_a_private_key_file_and_a_whole_config_are_accepted() {
    let d = tmp("open");
    let err = |cfg: &Config| {
        let e = format!("{:#}", hosted(&d, cfg).err().expect("refused"));
        assert!(!e.contains(KEY) && !e.contains(d.to_str().unwrap()), "{e}");
        e
    };
    err(&config());
    key(&d, 0o644);
    assert!(err(&config()).contains("chmod 600"));
    key(&d, 0o600);
    let h = hosted(&d, &config()).unwrap().unwrap();
    assert_eq!((h.key.as_str(), h.model.as_str()), (KEY, "big"));
    assert_eq!(h.url, "https://api.example.com/v1/chat/completions");
    assert_eq!(h.password.len(), 64);
    let again = hosted(&d, &config()).unwrap().unwrap();
    assert_ne!(h.password, again.password);

    let change: &[fn(&mut Config)] = &[
        |c| c.confined.provider = "other".into(),
        |c| c.confined.input_per_mtok = 0.0,
        |c| c.confined.output_per_mtok = f64::NAN,
        |c| c.confined.max_cost = -1.0,
        |c| c.confined.max_month = 0.0,
        |c| c.confined.currency = "EUR 1".into(),
        |c| c.providers[0].model = String::new(),
        |c| c.providers[0].url = "http://api.example.com".into(),
        |c| c.providers[0].url = "https://a:b@api.example.com".into(),
        |c| c.providers[0].token_env = "K".into(),
        // A variable that is set, so that only the rule refuses it.
        |c| {
            c.providers[0].token_env = "PATH".into();
            c.providers[0].token_file = String::new();
        },
    ];
    for (i, f) in change.iter().enumerate() {
        let mut c = config();
        f(&mut c);
        assert!(hosted(&d, &c).is_err(), "{i}");
    }
    assert!(hosted(&d, &Config::default()).unwrap().is_none());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_request_gets_the_model_and_no_field_the_provider_lacks() {
    let (d, h) = ready("fields");
    let asked = serde_json::json!({"model": "other", "messages": [], "stream": true,
        "top_k": 1, "reasoning_effort": "high", "max_tokens": 0});
    let held = h.take(body(asked)).unwrap();
    let want = serde_json::json!({"model": "big", "messages": [], "stream": true,
        "stream_options": {"include_usage": true}, "max_tokens": MAX_OUTPUT_TOKENS});
    assert_eq!(held.body, want);
    drop(held);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_whole_answer_costs_what_the_provider_counted_and_any_other_the_most() {
    let d = tmp("count");
    key(&d, 0o600);
    let mut cfg = config();
    cfg.confined.max_cost = 1.0;
    let h = Arc::new(hosted(&d, &cfg).unwrap().unwrap());
    let usage = r#"data: {"usage":{"prompt_tokens":1000,"completion_tokens":500}}"#;
    let mut before = 0;
    let mut cost = |parts: &[&str], complete: bool| {
        let mut held = h.take(small()).unwrap();
        let most = held.micro;
        for p in parts {
            held.read(p.as_bytes());
        }
        if complete {
            held.complete();
        }
        drop(held);
        let now = h.purse().spent;
        let this = now - std::mem::replace(&mut before, now);
        assert_eq!(h.purse().held, 0);
        (this, most)
    };
    // Split in the middle of a line, as it can arrive.
    let (a, b) = usage.split_at(20);
    assert_eq!(cost(&[a, b, "\n\n"], true).0, 2000);
    // The session hangs up right after the last line.
    assert_eq!(cost(&[usage, "\n\ndata: [DONE]\n\n"], false).0, 2000);
    for (parts, complete) in [
        (vec![usage], false),
        (vec!["data: {}"], true),
        (vec![], false),
        (
            vec![r#"{"usage":{"prompt_tokens":0,"completion_tokens":0}}"#],
            true,
        ),
    ] {
        let (this, most) = cost(&parts, complete);
        assert!(this == most && most > 30_000, "{parts:?}: {this} of {most}");
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn requests_side_by_side_cannot_pass_the_limit() {
    let (d, h) = ready("limit");
    let mut open = Vec::new();
    let why = loop {
        match h.take(small()) {
            Ok(held) => open.push(held),
            Err(why) => break why,
        }
        let p = h.purse();
        assert!(p.spent + p.held <= h.limit, "{} held", p.held);
        assert!(open.len() < 100, "no limit");
    };
    assert!(open.len() > 2, "{}", open.len());
    // The last one's answer was cut to what was left.
    assert!(open.last().unwrap().body["max_tokens"].as_u64() < Some(MAX_OUTPUT_TOKENS));
    assert!(why.contains("EUR 0.10") && why.contains("ctrl+q"), "{why}");
    drop(open);
    assert!(h.purse().spent <= h.limit && h.purse().held == 0);
    let bill = h.bill();
    assert!(
        bill.contains("because of this session's limit of EUR 0.10"),
        "{bill}"
    );
    // A prompt too long for the limit is refused before it is sent.
    let long = "x".repeat(200_000);
    let messages =
        serde_json::json!({"model": "x", "messages": [{"role": "user", "content": long}]});
    let (d2, h2) = ready("long");
    assert!(h2.take(body(messages)).is_err());
    for d in [d, d2] {
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[test]
fn the_month_adds_up_the_sessions_and_nothing_else() {
    let (d, h) = ready("month");
    let other = Arc::new(hosted(&d, &config()).unwrap().unwrap());
    std::fs::write(h.file(), "EUR 1000000\nUSD 5000000\n").unwrap();
    for h in [&h, &other] {
        let mut held = h.take(small()).unwrap();
        held.read(br#"{"usage":{"prompt_tokens":10000,"completion_tokens":0}}"#);
        held.complete();
    }
    let bill = h.bill();
    assert!(!bill.contains("refused"), "{bill}");
    assert!(
        bill.contains("cost about EUR 0.01 of at most EUR 0.10"),
        "{bill}"
    );
    assert!(
        bill.contains("this Mac: about EUR 1.02 of at most EUR 15.00."),
        "{bill}"
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn sessions_at_the_same_time_cannot_pass_the_months_limit() {
    let d = tmp("months");
    key(&d, 0o600);
    let mut cfg = config();
    cfg.confined.max_cost = 10.0;
    cfg.confined.max_month = 0.5;
    let mut all = Vec::new();
    for _ in 0..4 {
        let h = Arc::new(hosted(&d, &cfg).unwrap().unwrap());
        all.push(std::thread::spawn(move || {
            let held: Vec<Held> = (0..100).map_while(|_| h.take(small()).ok()).collect();
            (h, held)
        }));
    }
    let all: Vec<_> = all.into_iter().map(|t| t.join().unwrap()).collect();
    let took: u64 = all.iter().flat_map(|(_, held)| held).map(|h| h.micro).sum();
    let h = all[0].0.clone();
    assert!(
        took <= h.month_limit && took > h.month_limit * 9 / 10,
        "{took}"
    );
    assert_eq!(h.month_total().unwrap(), took);
    assert!(
        h.bill()
            .contains("because of this month's limit of EUR 0.50"),
        "{}",
        h.bill()
    );
    assert!(h.question(&d).is_err() || h.question(&d).unwrap().contains("EUR 0.00 of EUR 0.50"));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn an_amount_taken_before_a_crash_stays_spent_until_the_month_is_over() {
    let (d, h) = ready("crash");
    let held = h.take(small()).unwrap();
    let most = held.micro;
    // A crash runs no destructor.
    std::mem::forget(held);
    let next = Arc::new(hosted(&d, &config()).unwrap().unwrap());
    assert_eq!(next.month_total().unwrap(), most);
    // It is no session's own cost, and the next one works.
    assert_eq!(next.purse().spent, 0);
    assert_eq!(next.purse().held, 0);
    assert!(next.take(small()).is_ok());
    // Another month is another file.
    std::fs::rename(h.file(), d.join("cost-2000-01.txt")).unwrap();
    assert_eq!(next.month_total().unwrap(), 0);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_month_that_cannot_be_counted_sends_nothing() {
    let (d, h) = ready("torn");
    for text in ["EUR 10\nEUR\n", "EUR 10", "EUR x\n", "\n", "EUR 1.5\n"] {
        std::fs::write(h.file(), text).unwrap();
        let why = h.take(small()).err().expect(text);
        assert!(why.contains("cannot be counted"), "{why}");
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_session_starts_only_after_a_yes() {
    let (d, h) = ready("ask");
    std::fs::write(h.file(), "EUR 1234567\n").unwrap();
    let q = h.question(Path::new("/my/project")).unwrap();
    for part in [
        "/my/project goes to p (api.example.com)",
        "at most EUR 0.10",
        "EUR 13.76 of EUR 15.00",
    ] {
        assert!(q.contains(part), "{q}");
    }
    for (keys, want) in [
        ("y", true),
        ("Y", true),
        ("", false),
        ("\n", false),
        ("n", false),
        ("\u{3}", false),
    ] {
        assert_eq!(yes(&mut keys.as_bytes()).unwrap(), want, "{keys:?}");
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_month_another_process_holds_ends_the_wait() {
    let (d, h) = ready("held");
    let held = Month::lock(h.file()).unwrap();
    let start = Instant::now();
    let why = h.take(small()).err().unwrap();
    assert!(why.contains("another process"), "{why}");
    assert!(start.elapsed() < Duration::from_secs(20));
    drop(held);
    assert!(h.take(small()).is_ok());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn an_absurd_count_ends_the_session_and_the_month() {
    let (d, h) = ready("absurd");
    let mut held = h.take(small()).unwrap();
    let n = u64::MAX;
    let usage = format!(r#"{{"usage":{{"prompt_tokens":{n},"completion_tokens":{n}}}}}"#);
    held.read(usage.as_bytes());
    held.complete();
    drop(held);
    assert!(h.month_total().unwrap() > h.month_limit);
    assert!(h.take(small()).is_err());
    h.bill();
    let _ = std::fs::remove_dir_all(&d);
}

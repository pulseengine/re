//! Tests for the log scrubber. Secrets, home directories and private host names are built at
//! run time, so no scanner finds one here.

use super::*;

fn one(log: &str) -> String {
    scrub(log).0
}

/// The macOS directories a user's name follows.
const USERS: &str = concat!("/Us", "ers");
const VOLUMES: &str = concat!("/Vol", "umes");
/// A host on a private network.
const PRIVATE_HOST: &str = concat!("build.example.", "lan");

#[test]
fn every_class_is_replaced_and_counted() {
    let token = format!("ghp_{}", "aB3".repeat(12));
    let log = format!(
        "token {token}\nmkdir '/home/alice/x'\nfetch https://{PRIVATE_HOST}/a\n\
         from 192.0.2.7\nby bob@example.org\n"
    );
    let (out, n) = scrub(&log);
    for gone in [token.as_str(), "alice", PRIVATE_HOST, "192.0.2.7", "bob@"] {
        assert!(!out.contains(gone), "{gone} is left in:\n{out}");
    }
    let want = Counts {
        credentials: 1,
        home_paths: 1,
        hosts: 1,
        ips: 1,
        emails: 1,
    };
    assert_eq!(n, want);
}

#[test]
fn credentials_go_in_every_shape() {
    let hex = "0123456789abcdef".repeat(2);
    let mixed = "Zk3vQ9xT7bLm2RpW8sYc4HnD6fGjA1eU";
    let key = format!(
        "-----BEGIN {0}-----\nMIIabc\n-----END {0}-----",
        "PRIVATE KEY"
    );
    for (log, secret) in [
        ("Authorization: Bearer short-one".to_string(), "short-one"),
        ("git clone https://me:pw@github.com/a/b".to_string(), "pw@"),
        (format!("key={hex}"), hex.as_str()),
        (format!("key={mixed}"), mixed),
        (key, "MIIabc"),
    ] {
        let (out, n) = scrub(&log);
        assert!(!out.contains(secret), "{secret} is left in: {out}");
        assert_eq!(n.credentials, 1, "{out}");
    }
}

#[test]
fn an_unfinished_key_block_goes_to_the_end_of_the_log() {
    let log = format!("a\n-----BEGIN {}-----\nMIIabc\nMIIdef", "PRIVATE KEY");
    assert_eq!(one(&log), "a\n<credential>");
}

#[test]
fn runner_and_machine_names_go() {
    let (out, n) = scrub("Runner name: 'box-7'\nMachine name: 'box'\n");
    assert_eq!(out, "Runner name: <host>\nMachine name: <host>\n");
    assert_eq!(n.hosts, 2);
}

#[test]
fn what_a_diagnosis_needs_stays() {
    let digest = format!("sha256:{}", "0123456789abcdef".repeat(4));
    let log = format!(
        "test a_stop_reaches_re_through_zwinger_and_the_final_record_comes_back ... FAILED\n\
         panicked at src/worker/run_tests.rs:338:5:\n\
         error[E0277]: the type `[u8]` cannot be indexed by `std::ops::Range<u64>`\n\
         wasmtime@49.0.1 requires rustc 1.96.0\n\
         warning: wasmtime 49.0.1 needs rustc 1.96.0, Process exit code 101\n\
         at 12:34:56 get https://static.crates.io/crates/a\n{digest}\n"
    );
    assert_eq!(scrub(&log), (log.clone(), Counts::default()));
}

#[test]
fn a_lookalike_of_a_public_host_goes() {
    assert_eq!(one("https://evilgithub.com/x"), "https://<host>/x");
    assert_eq!(one("https://github.com.evil.net/x"), "https://<host>/x");
}

#[test]
fn scrubbing_twice_changes_nothing_more() {
    let log = format!("https://me:pw@{PRIVATE_HOST}/ 2001:db8::1 {USERS}/alice/re");
    let (once, _) = scrub(&log);
    assert_eq!(one(&once), once);
}

#[test]
fn addresses_go_and_rust_paths_stay() {
    assert_eq!(one("from 2001:db8::1: refused"), "from <ip>: refused");
    assert_eq!(one("ip:2001:db8::1"), "ip:<ip>");
    assert_eq!(one("[::1]:80 fe80::"), "[<ip>]:80 <ip>");
    assert_eq!(one("std::ops::Range and a::b"), "std::ops::Range and a::b");
}

/// `secret` in `log` is gone after the scrub.
fn gone(log: &str, secret: &str) {
    let (out, n) = scrub(log);
    assert!(!out.contains(secret), "{secret} is left in: {out}");
    assert!(n.credentials > 0, "{out}");
}

#[test]
fn a_key_with_slashes_goes_and_a_path_stays() {
    let aws = ["wJalrXUtnFEMI", "K7MDENG", "bPxRfiCYEXAMPLEKEY"].join("/");
    gone(&format!("found {aws} here"), "K7MDENG");
    let path = "target/debug/build/LibFoo2/src/generated/Parser10/mod.rs";
    assert_eq!(one(path), path);
}

#[test]
fn a_named_secret_goes_whatever_it_looks_like() {
    for log in [
        "password=hunter2",
        "DB_PASSWORD: \"hunter2\"",
        "API_TOKEN=hunter2-hunter2",
        "{\\\"client_secret\\\": \\\"hunter2hunter2\\\"}",
        "/blob?sv=1&sig=hunter2%2Bhunter2",
    ] {
        gone(log, "hunter2");
    }
    let path = "test signature::keyless::pinning::rejects_a_bad_leaf ... FAILED";
    assert_eq!(one(path), path);
    let diagnostic = "error: unexpected token: `}` in a list";
    assert_eq!(one(diagnostic), diagnostic);
}

#[test]
fn a_header_value_goes_to_the_end_of_its_line() {
    gone("Authorization: Token token=\"abc\", id=\"xyz\"", "xyz");
    gone("{\\\"Authorization\\\": \\\"Bearer abc\\\"}", "abc");
    assert!(one("Authorization: Bearer abc\nnext line").ends_with("\nnext line"));
}

#[test]
fn an_armored_key_block_goes() {
    let b = "PGP PRIVATE KEY BLOCK";
    gone(
        &format!("-----BEGIN {b}-----\nlQOYabc\n-----END {b}-----"),
        "lQOYabc",
    );
}

#[test]
fn separated_secrets_go() {
    let hex = "0123456789abcdef".repeat(2);
    gone(&format!("prefix_{hex}"), &hex);
    gone("id 01234567-89ab-cdef-0123-456789abcdef", "89ab-cdef");
    gone("k 8f3a-91c2_77be-04d5_6a1f-e920_3b7c-58d4", "91c2_77be");
}

#[test]
fn a_url_password_goes_with_its_host() {
    for url in [
        "https://me:p@ss/w0rd@buildbox/x",
        "https://tok@buildbox/x",
        "https://:pw@git.corp.example/x",
    ] {
        assert_eq!(one(url), "https://<credential>@<host>/x");
    }
    let package = "https://registry.npmjs.org/@scope/name";
    assert_eq!(one(package), package);
}

#[test]
fn a_named_secret_goes_whole() {
    for log in [
        "password=\"two words; a&b, rest\"",
        "token='two words rest'",
        "DB_PASSWORD=a&b;c,rest",
        "api_key=rest",
        "token=:rest",
    ] {
        gone(log, "rest");
    }
}

#[test]
fn a_url_password_with_quotes_or_brackets_goes() {
    for pw in ["p'w", "p\"w", "p<w>"] {
        let url = format!("https://me:{pw}@github.com/x");
        assert_eq!(one(&url), "https://<credential>@github.com/x");
    }
}

#[test]
fn a_path_before_a_key_does_not_hide_it() {
    let key = ["wJalrXUtnFEMI", "K7MDENG", "bPxRfiCYEXAMPLEKEY"].join("/");
    let path = "a/long/path/that/holds/only/plain/lower/case/words/in/it";
    gone(&format!("{path}/{key}"), "K7MDENG");
}

#[test]
fn a_token_right_after_a_word_goes() {
    gone(&format!("x{}{}", "AKIA", "ABCDEFGH12345678"), "ABCDEFGH");
}

#[test]
fn private_host_names_with_other_endings_go() {
    for host in [
        "ci01.corp.acme.ch",
        "build.intranet.acme.co.uk",
        "db.prod.corp",
        "wiki.intranet",
    ] {
        assert_eq!(
            one(&format!("dial {host}: refused")),
            "dial <host>: refused"
        );
    }
    for code in [
        "src/eval/run_tests.rs:3",
        "self.at.is_some()",
        "Cargo.toml",
        "foo.it",
    ] {
        assert_eq!(one(code), code);
    }
}

#[test]
fn a_secret_after_a_flag_an_arrow_or_a_wrapper_goes() {
    for log in [
        "login --password hunter2 now",
        "login --token abc-hunter2",
        "login --token \"two hunter2\"",
        "password => 'hunter2'",
        "password => hunter2",
        "password: Some(\"two hunter2\")",
        "got Bearer abcDEF123hunter2abc",
    ] {
        gone(log, "hunter2");
    }
    for text in [
        "cargo publish --token --dry-run",
        "docker login --password-stdin\nDocker login for 'ghcr.io' failed",
        "west sdk install --personal-access-token \"${GITHUB_TOKEN}\"; do",
        "if token == expected {",
        "a bearer authentication-scheme-name",
    ] {
        assert_eq!(one(text), text);
    }
}

#[test]
fn a_letters_only_provider_token_goes() {
    let key = "abcdefghijKLMNOPQRSTuvwxyzABCD";
    gone(&format!("x hf_{key}"), key);
}

#[test]
fn only_a_real_digest_stays_after_its_mark() {
    let key = "Zk3vQ9xT7bLm2RpW8sYc4HnD6fGjA1eU";
    gone(&format!("sha256:{key}"), key);
    let digest = format!("a@sha256:{}, b", "0123456789abcdef".repeat(4));
    assert_eq!(one(&digest), digest);
}

#[test]
fn windows_homes_and_joined_addresses_go() {
    assert_eq!(one(r"C:\\Users\\alice\\x"), r"C:\\Users\\<user>\\x");
    assert_eq!(one(r"c:\users\alice\x"), r"c:\users\<user>\x");
    assert_eq!(
        one("ip_10.0.0.5 v10.1.2.3 10.0.0.6_x"),
        "ip_<ip> v<ip> <ip>_x"
    );
    assert_eq!(one("1.2.3 and 300.1.1.1"), "1.2.3 and 300.1.1.1");
}

#[test]
fn quoted_bearers_and_odd_flag_values_go() {
    for log in [
        "Bearer \"abcDEF123hunter2abc\"",
        "bearer: abcDEF123hunter2abc",
        "x --password $hunter2",
        "x --password -hunter2x",
        r#"x --password "a\"hunter2""#,
    ] {
        gone(log, "hunter2");
    }
}

#[test]
fn code_words_and_base64_digests_stay() {
    for text in [
        "Token => TokenKind::Ident,",
        "match token => {",
        "error: --token requires a value",
        "self.items.at(3)",
        "got: sha256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=",
    ] {
        assert_eq!(one(text), text);
    }
}

#[test]
fn a_host_before_a_parenthesis_goes() {
    let text = "dial ci01.acme.ch(10.0.0.5:443)";
    assert_eq!(one(text), "dial <host>(<ip>:443)");
}

#[test]
fn a_user_on_another_volume_goes() {
    for home in [
        format!("{VOLUMES}/Data"),
        format!("/mnt/c{USERS}"),
        format!("{VOLUMES}/Data{USERS}"),
        format!("{VOLUMES}/Data/home"),
        format!("/System{VOLUMES}/Data{USERS}"),
    ] {
        let path = |name: &str| format!("run {home}/{name}/x");
        assert_eq!(one(&path("alice")), path("<user>"));
    }
}

#[test]
fn a_secret_without_a_digit_goes_after_a_flag_or_an_arrow() {
    for log in [
        "x --token hunterSECRET now",
        "x --token hunter\\\"SECRET",
        "x --token averylonghunterSECRET",
        "api_key => hunterSECRET,",
        "token => abc-hunterSECRET",
    ] {
        gone(log, "SECRET");
    }
    gone("x --token abcdefghijklmnop", "abcdefghijklmnop");
}

/// Anyone can write a log: a long word of colons must not take quadratic time.
#[test]
fn a_long_word_of_colons_is_quick() {
    let log = "::a".repeat(100_000);
    let start = std::time::Instant::now();
    scrub(&log);
    assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
}

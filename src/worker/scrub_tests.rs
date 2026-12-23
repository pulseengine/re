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
    let url = format!("https://me:pw@{PRIVATE_HOST}/ 2001:db8::1 {USERS}/alice/re");
    let flag = format!("--token --{} x y", "deadbeef".repeat(4));
    for log in [url, flag] {
        let (once, _) = scrub(&log);
        assert_eq!(one(&once), once);
    }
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

/// A name with a mark hides the rest of its line, so nothing around the value can save it.
#[test]
fn everything_after_a_named_secret_goes() {
    for log in [
        "x --password => hunter2",
        "credentials: password => hunter2",
        "api_key => password => hunter2",
        "token => f(password=>hunter2)",
        "x --token => hunter2",
        "x --token Bearer hunter2",
        "x --password Bearer abcDEF123hunter2abc",
        "x --token $OLD --password hunter2",
        "password: Bearer hunter2",
        "API_TOKEN=Bearer hunter2",
        "token: x, then hunter2",
        "password: :hunter2",
        "password:\u{a0}hunter2",
        "password:hunter2",
        "password:x hunter2",
        "Token::new(\"a\", \"hunter2\")",
        "Password ::new(\"hunter2\")",
        "token := x hunter2",
        "x --token bearer hunter2",
        "x --token basic a hunter2",
        "Password::new(\"hunter2\")",
        "SecretString::from(\\\"hunter2\\\")",
        "Token::<A>::parse(Some('hunter2'))",
        "Token::of(a, b(\"hunter2\"))",
    ] {
        gone(log, "hunter2");
    }
    assert_eq!(
        one("token: x y\nnext line"),
        "token: <credential>\nnext line"
    );
    for text in [
        "error: --token requires a value",
        "token::x and signature::y",
        "at signature::verify(key)",
    ] {
        assert_eq!(one(text), text);
    }
}

/// A name and a mark at the end of a line hide the next line that is not blank.
#[test]
fn a_value_on_the_next_line_goes() {
    for log in [
        "password:\n  hunter2",
        "password:\r\n\r\n  hunter2",
        "password: |\n  hunter2",
        "token: Bearer:\n  hunter2",
        "password = \"\\\n  hunter2\"",
        "credentials:\n  password:\n    hunter2",
        "credentials:\n  registry:\n    hunter2",
        "password: Some(\n    \"hunter2\",\n)",
        "password: Some(\n    'hunter2',\n)",
        "token = Token(\n    Inner {\n        \"hunter2\"",
        "let p = Some(Password::new(\n    \"hunter2\",",
        "password:\rhunter2",
    ] {
        gone(log, "hunter2");
    }
    // Without a mark on its own line, a name says nothing about the next one.
    // Below an open bracket, a line without a quote explains the source.
    for log in [
        "input not supplied: token\n=== next",
        "3 | fn a(token: &str) {\n  |             ^^^^ expected `u8`",
        "use signature::{\n    verify,",
    ] {
        assert_eq!(one(log).lines().last(), log.lines().last());
    }
    let log = "token:\n  a\n  b: c\n";
    assert_eq!(one(log), "token:\n  <credential>\n  b: c\n");
}

/// A value counts once, also when an earlier rule has masked it.
#[test]
fn a_named_secret_counts_once() {
    for between in [" ", "\n  "] {
        let log = format!("token:{between}ghp_{}", "aB3".repeat(12));
        assert_eq!(scrub(&log).1.credentials, 1, "{log}");
    }
}

/// What the rule costs: harmless text after such a name goes too.
#[test]
fn harmless_text_after_a_secrets_name_goes_too() {
    for (log, left) in [
        (
            "error: unexpected token: `}`",
            "error: unexpected token: <credential>",
        ),
        ("Token => Kind::Ident,", "Token => <credential>"),
        ("oauth token: status 403", "oauth token: <credential>"),
        ("if token == expected {", "if token =<credential>"),
    ] {
        assert_eq!(one(log), left);
    }
}

/// Lines the by-line rules alone let through and the by-value rules hide.
#[test]
fn a_mark_or_a_token_on_the_next_line_goes() {
    for log in [
        "password\n: hunter2",
        "password\n=\nhunter2",
        "password\n = hunter2",
        "password\n => hunter2",
        "password\n::new(\"hunter2\")",
        "\"token\"\n: \"hunter2\"",
        "DB_PASSWORD\n: x::new(\n    \"hunter2\")",
        "password\n: Some('hunter2')",
        "token => password\n => hunter2",
        "token => password => hunter2",
    ] {
        gone(log, "hunter2");
    }
    for log in [
        "Bearer\nabcDEF123hunter2abc",
        "password=password Bearer\nabcDEF123hunter2abc",
        "password: Bearer Bearer\n: abcDEF123hunter2abc",
        "password --token Bearer\nabcDEF123hunter2abc",
        "token: Bearer\r\n  abcDEF123hunter2abc",
    ] {
        gone(log, "hunter2");
    }
}

/// No set of rules may let through what another one hides, in any order of names and marks.
#[test]
fn what_one_set_of_rules_hides_stays_hidden() {
    let names = ["password", "token", "--token", "\"token\"", "Bearer", "sig"];
    let marks = [
        " ",
        "=",
        ": ",
        " => ",
        ": \"",
        " Bearer ",
        "::new(\"",
        ":\n  ",
        "\n: ",
        "\n=\n",
        "\n => ",
        "\n::new(\"",
        " Bearer\n",
        ": Some(\n  \"",
        ": <",
        "\r\n",
    ];
    let secrets = [
        "hunter2",
        "abcDEF123hunter2abc",
        "=hunter2x",
        "two hunter2 w",
    ];
    let (mut tried, mut hidden) = (0, 0);
    for (a, m) in names.iter().flat_map(|a| marks.map(|m| (a, m))) {
        for (b, n) in names.iter().flat_map(|b| marks.map(|n| (b, n))) {
            for secret in secrets {
                let log = format!("{a}{m}{b}{n}{secret} é");
                let shown = |text: &str| text.contains("hunter2");
                let sets = [hide_lines(&log), hide_values(&log), hide_alone(&log)];
                assert!(
                    sets.iter()
                        .all(|s| s.lines().count() == log.lines().count())
                );
                tried += 1;
                if !sets.iter().all(|s| shown(s)) {
                    hidden += 1;
                    let all = named_secrets(&log, &mut 0);
                    assert!(!shown(&all), "{log:?} -> {all:?}");
                }
            }
        }
    }
    assert!(hidden > tried / 2, "{hidden} of {tried}");
}

/// A name inside a value cuts it short; the rules for unnamed values still have to see it whole.
#[test]
fn a_name_inside_a_random_value_does_not_save_it() {
    gone(
        "sha256:Zk3vQ9xT7bLm2RpW8sYc4HnD6fGjA1eUabcdeftoken==",
        "Zk3vQ9",
    );
    gone("api_key/abcDEF123hunter2abccredentials==", "hunter2");
}

/// The line goes from the first difference on, never through the middle of a mask.
#[test]
fn only_what_both_versions_show_stays() {
    for (a, b, both) in [
        ("a é b", "a é b", "a é b"),
        ("a é <credential>", "a é b", "a é <credential>"),
        ("a <credential>", "a <b", "a <credential>"),
        ("a <credential> b", "a <credential>", "a <credential>"),
        (
            "a <credential> b c",
            "a <credential> b <credential>",
            "a <credential> b <credential>",
        ),
        ("a é\r", "a è\r", "a <credential>\r"),
    ] {
        assert_eq!(shown_in_both(a, b), both);
        assert_eq!(shown_in_both(b, a), both);
    }
    let (s, n) = scrub("<credential> password=hunter2 x");
    assert_eq!((s.contains("hunter2"), n.credentials), (false, 1), "{s}");
}

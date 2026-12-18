//! Scrub a CI log before it enters the worker's workspace (REQ-WORKER-002).
//!
//! Replaced, each by a fixed marker, and counted per class:
//! - credentials: known token shapes, `Authorization` values, URL passwords, private key
//!   blocks, and long strings that look random (see [`looks_random`]);
//! - the user's name in home paths, and the runner and machine names the runner prints;
//! - e-mail addresses, IP addresses, and host names outside [`PUBLIC_HOSTS`].
//!
//! Digests marked `sha256:` stay: a checksum mismatch cannot be diagnosed without them.
//! Every other long hex string goes, commit ids included, because a secret can be hex too.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde::Serialize;

/// Hosts that may stay in a log, with their subdomains.
pub const PUBLIC_HOSTS: &[&str] = &[
    "crates.io",
    "debian.org",
    "docker.io",
    "docs.rs",
    "ghcr.io",
    "github.com",
    "githubusercontent.com",
    "npmjs.org",
    "pypi.org",
    "rust-lang.org",
    "sigstore.dev",
    "ubuntu.com",
];

/// How many values of each class were replaced.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub credentials: usize,
    pub home_paths: usize,
    pub hosts: usize,
    pub ips: usize,
    pub emails: usize,
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a fixed pattern compiles")
}

static KEY_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?(?:-----END [A-Z ]*PRIVATE KEY-----|\z)")
});
static AUTH: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?i)(authorization["']?\s*[:=]\s*["']?)[^\r\n"']+"#));
static URL_PASSWORD: LazyLock<Regex> =
    LazyLock::new(|| re(r"([a-zA-Z][a-zA-Z0-9+.-]*://)[^/\s@]+@"));
static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|glpat-[A-Za-z0-9_-]{20,}",
        r"|sk-[A-Za-z0-9_-]{20,}|xox[abprs]-[A-Za-z0-9-]{10,}|(?:AKIA|ASIA)[A-Z0-9]{16}",
        r"|npm_[A-Za-z0-9]{30,}|eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]*)"
    ))
});
static LONG: LazyLock<Regex> = LazyLock::new(|| re(r"(sha256:)?([A-Za-z0-9+_-]{32,}={0,2})"));
static EMAIL: LazyLock<Regex> =
    LazyLock::new(|| re(r"[A-Za-z0-9._%+-]+@(?:[A-Za-z0-9-]+\.)+[A-Za-z]{2,}\b"));
static HOME: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(/home/|/Users/|[A-Za-z]:\\Users\\)[^/\\\s:'"`,;)<>]+"#));
static MACHINE: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)((?:Runner|Machine) name: )[^\r\n]+"));
static IPV4: LazyLock<Regex> = LazyLock::new(|| re(r"\b\d{1,3}(?:\.\d{1,3}){3}\b"));
/// A whole word with two or more colons, so no part of a Rust path (`std::ops`) is taken alone.
static IPV6: LazyLock<Regex> = LazyLock::new(|| re(r"\w*(?:(?:::?\w+)+(?:::)?|::)"));
static URL_HOST: LazyLock<Regex> =
    LazyLock::new(|| re(r"([a-zA-Z][a-zA-Z0-9+.-]*://)([A-Za-z0-9.-]+)"));
static BARE_HOST: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"(?i)\b(?:[a-z0-9-]+\.)+",
        r"(?:ai|arpa|box|cloud|com|de|dev|eu|internal|io|lan|local|net|org)\b"
    ))
});

/// The scrubbed log, and how many values of each class were replaced.
pub fn scrub(log: &str) -> (String, Counts) {
    let mut n = Counts::default();
    let mut s = replace(&KEY_BLOCK, log, &mut n.credentials, |_| {
        Some("<credential>".into())
    });
    for prefixed in [&AUTH, &URL_PASSWORD] {
        s = replace(prefixed, &s, &mut n.credentials, |c| {
            let at = if c[0].ends_with('@') { "@" } else { "" };
            Some(format!("{}<credential>{at}", &c[1]))
        });
    }
    s = replace(&TOKEN, &s, &mut n.credentials, |_| {
        Some("<credential>".into())
    });
    s = replace(&EMAIL, &s, &mut n.emails, |_| Some("<email>".into()));
    s = replace(&HOME, &s, &mut n.home_paths, |c| {
        Some(format!("{}<user>", &c[1]))
    });
    s = replace(&MACHINE, &s, &mut n.hosts, |c| {
        Some(format!("{}<host>", &c[1]))
    });
    s = replace(&LONG, &s, &mut n.credentials, |c| {
        (c.get(1).is_none() && looks_random(&c[2])).then(|| "<credential>".into())
    });
    s = replace(&IPV4, &s, &mut n.ips, |c| {
        c[0].parse::<IpAddr>().is_ok().then(|| "<ip>".into())
    });
    s = replace(&IPV6, &s, &mut n.ips, |c| {
        ipv6_start(&c[0]).map(|at| format!("{}<ip>", &c[0][..at]))
    });
    s = replace(&URL_HOST, &s, &mut n.hosts, |c| {
        (!is_public(&c[2])).then(|| format!("{}<host>", &c[1]))
    });
    s = replace(&BARE_HOST, &s, &mut n.hosts, |c| {
        (!is_public(&c[0])).then(|| "<host>".into())
    });
    (s, n)
}

/// Replace each match `with` gives a text for, and count those.
fn replace(
    pattern: &Regex,
    text: &str,
    count: &mut usize,
    with: impl Fn(&Captures) -> Option<String>,
) -> String {
    pattern
        .replace_all(text, |c: &Captures| match with(c) {
            Some(new) => {
                *count += 1;
                new
            }
            None => c[0].to_string(),
        })
        .into_owned()
}

/// Where an IPv6 address that runs to the end of `word` starts: at its start, or after a label
/// (`ip:2001:db8::1`). An address without a digit is taken for a Rust path.
fn ipv6_start(word: &str) -> Option<usize> {
    std::iter::once(0)
        .chain(word.match_indices(':').map(|(i, _)| i + 1))
        .find(|&at| {
            let rest = &word[at..];
            rest.contains(|c: char| c.is_ascii_digit()) && rest.parse::<IpAddr>().is_ok()
        })
}

fn is_public(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    PUBLIC_HOSTS.iter().any(|p| {
        host.strip_suffix(p)
            .is_some_and(|sub| sub.is_empty() || sub.ends_with('.'))
    })
}

/// Whether a string of 32 or more characters looks like a key and not like a name: all hex;
/// or letters of both cases with digits; or letters and at least four digits with no
/// separator. The last two also need at least 3.5 bits of entropy per character. Test and
/// crate names (`a_stop_reaches_re_through_zwinger`) are none of these.
fn looks_random(s: &str) -> bool {
    let body = s.trim_end_matches('=');
    if body.chars().all(|c| c.is_ascii_hexdigit()) {
        return true;
    }
    let digits = body.chars().filter(char::is_ascii_digit).count();
    let lower = body.chars().any(|c| c.is_ascii_lowercase());
    let upper = body.chars().any(|c| c.is_ascii_uppercase());
    let unbroken = !body.contains(['_', '-']);
    let mixed = lower && upper && digits > 0;
    (mixed || (unbroken && digits >= 4)) && entropy(body) >= 3.5
}

/// Shannon entropy in bits per character.
fn entropy(s: &str) -> f64 {
    let mut seen: HashMap<char, usize> = HashMap::new();
    for c in s.chars() {
        *seen.entry(c).or_default() += 1;
    }
    let len = s.chars().count() as f64;
    seen.values()
        .map(|&n| n as f64 / len)
        .map(|p| -p * p.log2())
        .sum()
}

#[cfg(test)]
#[path = "scrub_tests.rs"]
mod tests;

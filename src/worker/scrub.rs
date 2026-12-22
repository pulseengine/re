//! Scrub a CI log before it enters the worker's workspace (REQ-WORKER-002).
//!
//! Replaced, each by a fixed marker, and counted per class:
//! - credentials: known token shapes, `Authorization` values, URL passwords, private key
//!   blocks, and long strings that look random (see [`looks_random`]);
//! - the user's name in home paths, and the runner and machine names the runner prints;
//! - e-mail addresses, IP addresses, and host names outside [`PUBLIC_HOSTS`].
//!
//! Not found: a host name of one word outside a URL, and a short secret that nothing names.
//!
//! Digests marked `sha256:` stay: a checksum mismatch cannot be diagnosed without them.
//! Every other long hex string goes, commit ids included, because a secret can be hex too.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};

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
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    pub credentials: usize,
    pub home_paths: usize,
    pub hosts: usize,
    pub ips: usize,
    pub emails: usize,
}

impl Counts {
    /// Add the counts of another text.
    pub fn add(&mut self, other: &Counts) {
        self.credentials += other.credentials;
        self.home_paths += other.home_paths;
        self.hosts += other.hosts;
        self.ips += other.ips;
        self.emails += other.emails;
    }
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a fixed pattern compiles")
}

static KEY_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----.*?",
        r"(?:-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----|\z)"
    ))
});
/// To the end of the line: a header's value can hold quotes of its own.
static AUTH: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?i)(authorization\\*["']?\s*[:=]\s*)[^\r\n]+"#));
/// With a colon, up to the last `@` before a space: a password can hold `@`, `/` and quotes.
static URL_PASSWORD: LazyLock<Regex> =
    LazyLock::new(|| re(r"([a-zA-Z][a-zA-Z0-9+.-]*://)(?:[^/\s@:]*:\S*|[^/\s@]+)@"));
const PASSWORD: &str = r"(?:passw(?:or)?d|passphrase)[\w-]*";
const SECRET: &str = concat!(
    r"(?:secret|token|credential|api[_-]?key|access[_-]?key|private[_-]?key|signature)",
    r"[\w-]*"
);
/// What may stand between a name and its value.
const IS: &str = r"(?:=>|:=|[:=])\s*";
/// Values named as a secret, whatever they look like. A quoted value goes up to its quote, also
/// inside a wrapper (`Some("x")`), and one after `=` up to the next space. After a colon, a secret that is not a
/// password needs eight characters, so `unexpected token: x` stays; a second colon makes it a
/// Rust path (`signature::keyless`).
static NAMED: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    let name = format!(r#"(?i)((?:{PASSWORD}|{SECRET})\\*["']?\s*"#);
    vec![
        re(&format!(r#"{name}{IS}(?:[\w:]+\(\s*)*\\*")[^"\r\n]+"#)),
        re(&format!(r#"{name}{IS}(?:[\w:]+\(\s*)*\\*')[^'\r\n]+"#)),
        re(&format!(r#"{name}:?=\s*)[^\s"'<=>]\S*"#)),
        re(&format!(r#"(?i)({PASSWORD}\\*["']?\s*:\s*)[^\s"'`<:]\S*"#)),
        re(&format!(
            r#"(?i)({SECRET}\\*["']?\s*:\s*)[^\s"'`<:]\S{{7,}}"#
        )),
        re(r#"(?i)(\b(?:key|sig)=)[^\s"'<=]\S{7,}"#),
    ]
});
/// `token => x`, without quotes. Unless the name is a password's, a path, a call or a value
/// under eight characters is code (`Token => Kind::Ident`).
static ARROW: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r#"(?i)((?:{PASSWORD}|{SECRET})\\*["']?\s*=>\s*)([^\s"'<=>{{]\S*)"#
    ))
});
/// `--token x`, on one line. The name of a variable (`"$TOKEN"`) is no secret and stays, and
/// so does a short plain word after a flag that is not a password's (`--token requires a value`).
static FLAG: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r#"(?i)(--(?:[\w-]*-)?(?:{PASSWORD}|{SECRET})[ \t]+)("(?:\\.|[^"\\\r\n])*"|'[^'\r\n]*'|[^\s"'<-]\S*|-[^\s-]\S{{3,}})"#
    ))
});
static VARIABLE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"^["']?\$\{?[A-Z_][A-Z0-9_]*\}?["';)]*$"#));
/// A value with a digit in it: `bearer` is a word too.
static BEARER: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"(?i)\b(bearer(?:\\*["']?\s*[:=]\s*|\s+)\\*["']?)([a-z0-9._~+/=-]{16,})"#)
});
static UUID: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)\b[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\b"));
static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|glpat-[A-Za-z0-9_-]{20,}",
        r"|\bsk-[A-Za-z0-9_-]{20,}|xox[abprs]-[A-Za-z0-9-]{10,}|(?:AKIA|ASIA)[A-Z0-9]{16}",
        r"|npm_[A-Za-z0-9]{30,}|hf_[A-Za-z0-9]{20,}|eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]*)"
    ))
});
static LONG: LazyLock<Regex> = LazyLock::new(|| re(r"(sha256:)?([A-Za-z0-9+/%_-]{32,}={0,2})"));
static EMAIL: LazyLock<Regex> =
    LazyLock::new(|| re(r"[A-Za-z0-9._%+-]+@(?:[A-Za-z0-9-]+\.)+[A-Za-z]{2,}\b"));
static HOME: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(/home/|/Users/|/Volumes/[^/\s]+/(?:(?i:users|home)/)?|/mnt/[a-z]/(?i:users)/|[A-Za-z]:\\+(?i:users)\\+)[^/\\\s:'"`,;)<>]+"#,
    )
});
static MACHINE: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)((?:Runner|Machine) name: )[^\r\n]+"));
/// Also right after a letter or `_` (`ip_10.0.0.5`), but not within a longer number.
static IPV4: LazyLock<Regex> = LazyLock::new(|| re(r"(^|\D)(\d{1,3}(?:\.\d{1,3}){3})(\d*)"));
/// A whole word with two or more colons, so no part of a Rust path (`std::ops`) is taken alone.
static IPV6: LazyLock<Regex> = LazyLock::new(|| re(r"\w*(?:(?:::?\w+)+(?:::)?|::)"));
static URL_HOST: LazyLock<Regex> =
    LazyLock::new(|| re(r"([a-zA-Z][a-zA-Z0-9+.-]*://(?:<credential>@)?)([A-Za-z0-9.-]+)"));
/// Up to the last ending in the word, so no part of a name stays.
static BARE_HOST: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"(?i)\b(?:[a-z0-9-]+\.)+",
        r"(?:ai|arpa|box|cloud|com|corp|de|dev|eu|internal|intranet|io|lan|local|localdomain",
        r"|net|org",
        r"|(at|au|be|br|ca|ch|cn|cz|dk|es|fi|fr|ie|it|jp|kr|nl|no|nz|pt|ru|se|uk|us))\b(\(?)"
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
    for whole in [&TOKEN, &UUID] {
        s = replace(whole, &s, &mut n.credentials, |_| {
            Some("<credential>".into())
        });
    }
    s = named_secrets(s, &mut n.credentials);
    s = replace(&EMAIL, &s, &mut n.emails, |_| Some("<email>".into()));
    s = replace(&HOME, &s, &mut n.home_paths, |c| {
        Some(format!("{}<user>", &c[1]))
    });
    s = replace(&MACHINE, &s, &mut n.hosts, |c| {
        Some(format!("{}<host>", &c[1]))
    });
    s = replace(&LONG, &s, &mut n.credentials, |c| {
        let Some(mark) = c.get(1) else {
            return mask_random(&c[2]);
        };
        // 32 bytes in base64: a digest too, as Nix and npm print it.
        if c[2].len() == 44 && c[2].trim_end_matches('=').len() == 43 {
            return None;
        }
        let (digest, rest) = c[2].split_at_checked(64).unwrap_or(("", &c[2]));
        let hex = !digest.is_empty() && digest.chars().all(|c| c.is_ascii_hexdigit());
        if hex && !rest.starts_with(|c: char| c.is_ascii_alphanumeric()) {
            return mask_random(rest).map(|r| format!("{}{digest}{r}", mark.as_str()));
        }
        Some(format!("{}{MASK}", mark.as_str()))
    });
    s = replace(&IPV4, &s, &mut n.ips, |c| {
        let whole = c[3].is_empty() && c[2].parse::<IpAddr>().is_ok();
        whole.then(|| format!("{}<ip>", &c[1]))
    });
    s = replace(&IPV6, &s, &mut n.ips, |c| {
        ipv6_start(&c[0]).map(|at| format!("{}<ip>", &c[0][..at]))
    });
    s = replace(&URL_HOST, &s, &mut n.hosts, |c| {
        (!is_public(&c[2])).then(|| format!("{}<host>", &c[1]))
    });
    s = replace(&BARE_HOST, &s, &mut n.hosts, |c| {
        // A country's ending counts from three labels on, and not as a method's name:
        // `foo.it` and `self.items.at(3)` are code.
        let host = c[0].trim_end_matches('(');
        let code = c.get(1).is_some_and(|end| {
            let method = matches!(end.as_str(), "at" | "be" | "is" | "it" | "no");
            host.matches('.').count() < 2 || method && !c[2].is_empty()
        });
        (!code && !is_public(host)).then(|| format!("<host>{}", &c[2]))
    });
    (s, n)
}

/// `s` without the values that something next to them names as a secret.
fn named_secrets(mut s: String, count: &mut usize) -> String {
    for named in NAMED.iter() {
        s = replace(named, &s, count, |c| Some(format!("{}{MASK}", &c[1])));
    }
    s = replace(&FLAG, &s, count, |c| {
        let word = c[2].len() <= 10 && c[2].chars().all(|c| c.is_ascii_lowercase());
        let stays = word && !is_password(&c[1]) || VARIABLE.is_match(&c[2]);
        (!stays).then(|| format!("{}{MASK}", &c[1]))
    });
    s = replace(&ARROW, &s, count, |c| {
        let code = c[2].len() < 8 || c[2].contains("::") || c[2].contains('(');
        (is_password(&c[1]) || !code).then(|| format!("{}{MASK}", &c[1]))
    });
    replace(&BEARER, &s, count, |c| {
        c[2].contains(|c: char| c.is_ascii_digit())
            .then(|| format!("{}{MASK}", &c[1]))
    })
}

fn is_password(name: &str) -> bool {
    name.to_ascii_lowercase().contains("pass")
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
        // No address is longer; without this a long word of colons takes quadratic time.
        .filter(|&at| word.len() - at <= 45)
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

/// `run` with its random-looking parts masked; `None` when it has none. Base64 can hold `/`, so
/// every stretch of [`MIN_RANDOM`] characters is judged across slashes, and each part between
/// slashes that such a stretch touches goes. A path before a key cannot hide it that way.
fn mask_random(run: &str) -> Option<String> {
    let mut random = vec![false; run.len()];
    if run.contains('/') {
        for (at, w) in run.as_bytes().windows(MIN_RANDOM).enumerate() {
            if changes_like_base64(w) {
                random[at..at + MIN_RANDOM].fill(true);
            }
        }
    }
    let mut out: Vec<&str> = Vec::new();
    let (mut at, mut masked) = (0, false);
    for part in run.split('/') {
        let touched = random[at..at + part.len()].contains(&true);
        at += part.len() + 1;
        if !(touched || part.len() >= MIN_RANDOM && looks_random(part)) {
            out.push(part);
        } else {
            masked = true;
            if out.last() != Some(&MASK) {
                out.push(MASK);
            }
        }
    }
    masked.then(|| out.join("/"))
}

const MASK: &str = "<credential>";

/// The shortest string judged by its look.
const MIN_RANDOM: usize = 32;

/// Letters of both cases and digits that change class at four of ten steps or more. Random
/// base64 changes at six of ten; a path with capitals and digits, at three at most.
fn changes_like_base64(s: &[u8]) -> bool {
    let class = |c: &u8| match c {
        b'a'..=b'z' => 1,
        b'A'..=b'Z' => 2,
        b'0'..=b'9' => 3,
        _ => 0,
    };
    let classes: Vec<u8> = s.iter().map(class).filter(|&c| c != 0).collect();
    let changes = classes.windows(2).filter(|w| w[0] != w[1]).count();
    (1..=3).all(|c| classes.contains(&c)) && changes * 10 >= classes.len() * 4
}

/// Whether a string of [`MIN_RANDOM`] or more characters looks like a key and not like a name:
/// a part between `_` and `-` that long and all hex; or, with at least 3.5 bits of entropy per
/// character, letters of both cases with digits, or at least four digits and no separator, or
/// three digits in ten characters. Test and crate names are none of these.
fn looks_random(s: &str) -> bool {
    let body = s.trim_end_matches('=');
    let hex = |p: &str| p.len() >= MIN_RANDOM && p.chars().all(|c| c.is_ascii_hexdigit());
    if body.split(['_', '-']).any(hex) {
        return true;
    }
    let digits = body.chars().filter(char::is_ascii_digit).count();
    let lower = body.chars().any(|c| c.is_ascii_lowercase());
    let upper = body.chars().any(|c| c.is_ascii_uppercase());
    let mixed = lower && upper && digits > 0;
    let unbroken = !body.contains(['_', '-']) && digits >= 4;
    let dense = digits * 10 >= body.len() * 3;
    (mixed || unbroken || dense) && entropy(body) >= 3.5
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

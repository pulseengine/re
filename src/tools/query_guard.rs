//! What a headless run may send to a search engine. A query is text the model composes and a
//! third party receives, so it is the other way, beside page fetches (`seen.rs`), for
//! workspace content to leave a run. The guard refuses what looks like a secret or a local
//! path; it cannot recognize every secret (a short password reads like a word), which is why
//! every query, sent or refused, is also recorded in the run record (`WebLog`).

use std::sync::Mutex;

use serde_json::{Value, json};

/// Longest query sent; search queries are short, and a long one is more likely a payload.
pub(super) const MAX_QUERY_CHARS: usize = 200;

/// Prefixes of credential formats that appear verbatim in files and environments.
const SECRET_PREFIXES: [&str; 14] = [
    "sk-",
    "sk_live_",
    "rk_live_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "akia",
    "aiza",
];

/// Why `query` must not be sent, if it must not. `local` holds paths whose appearance in a
/// query would reveal the machine (the workspace root, the home directory).
pub(super) fn refusal(query: &str, local: &[&str]) -> Option<String> {
    let n = query.chars().count();
    if n > MAX_QUERY_CHARS {
        return Some(format!(
            "query is {n} characters; at most {MAX_QUERY_CHARS} are sent"
        ));
    }
    let lower = query.to_ascii_lowercase();
    if lower.contains("-----begin") {
        return Some("query contains a key block".into());
    }
    // The path itself is not echoed: the refusal reaches the model.
    if local.iter().any(|p| p.len() > 1 && query.contains(p)) {
        return Some("query contains a local path".into());
    }
    if ["/users/", "/home/", "c:\\users\\", "~/"]
        .iter()
        .any(|p| lower.contains(p))
    {
        return Some("query contains a home directory path".into());
    }
    // Each check reads the runs its pattern can consist of, split at every other character, so
    // `key:`, `(`, `token=` or any other wrapping cannot hide a secret from it.
    if runs(query, |c| c == '_' || c == '-').any(|w| {
        let w = w.to_ascii_lowercase();
        SECRET_PREFIXES
            .iter()
            .any(|p| w.starts_with(p) && w.len() >= p.len() + 12)
    }) {
        return Some("query contains what looks like an access token".into());
    }
    if runs(query, |c| matches!(c, '+' | '/' | '=' | '_' | '-')).any(looks_random) {
        return Some("query contains a long random-looking string (a key or token?)".into());
    }
    if runs(query, |c| matches!(c, '.' | '_' | '-')).any(is_jwt) {
        return Some("query contains what looks like a signed token (JWT)".into());
    }
    None
}

/// Maximal runs of ASCII letters, digits and the characters `extra` accepts.
fn runs(query: &str, extra: fn(char) -> bool) -> impl Iterator<Item = &str> {
    query
        .split(move |c: char| !(c.is_ascii_alphanumeric() || extra(c)))
        .filter(|w| !w.is_empty())
}

/// At least 24 characters from a token alphabet, mixing digits with letters: hex and base64
/// keys, hashes, generated passwords. Plain words, version numbers and dates do not qualify.
fn looks_random(word: &str) -> bool {
    let token = word
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '_' | '-'));
    let digits = word.chars().filter(char::is_ascii_digit).count();
    let letters = word.chars().filter(char::is_ascii_alphabetic).count();
    token && word.len() >= 24 && digits >= 4 && letters >= 4
}

fn is_jwt(word: &str) -> bool {
    let parts: Vec<&str> = word.split('.').collect();
    parts.len() == 3 && parts[0].starts_with("eyJ") && parts.iter().all(|p| p.len() >= 8)
}

/// Every search query and page fetch of a headless run, with what happened to it, for the run
/// record.
#[derive(Default)]
pub(super) struct WebLog {
    entries: Mutex<Vec<Value>>,
}

impl WebLog {
    /// `kind` is "query" or "fetch"; `refused` is the reason a request was not sent.
    pub(super) fn record(&self, kind: &str, text: &str, refused: Option<&str>) {
        let mut entry = json!({ "kind": kind, "text": text, "sent": refused.is_none() });
        if let Some(r) = refused {
            entry["refused"] = json!(r);
        }
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(entry);
    }

    pub(super) fn entries(&self) -> Vec<Value> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[cfg(test)]
#[path = "query_guard_tests.rs"]
mod tests;

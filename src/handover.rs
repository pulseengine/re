//! Token hand-over from `re mcp-serve` to the `re exec` child of each turn.
//!
//! A process's environment is readable by other processes of the same user from its exec
//! until it turns non-dumpable ([`crate::harden`]), so a token must not be in a child's
//! environment at all. The parent takes the token variables out of it and sends them as the
//! first line of the child's stdin, one JSON object; the prompt follows. The child reads that
//! line after it has turned non-dumpable and keeps the values in memory, where [`var`] finds
//! them before the environment.
//!
//! On unix that stdin is a socket pair, not a pipe: `/proc/<pid>/fd/0` of a pipe can be
//! opened by a same-user process in the same startup window, a socket cannot.

use std::collections::BTreeMap;
use std::io::BufRead;
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow};

/// The variable that carries the `[server]` endpoint's token.
pub const SERVER_TOKEN: &str = "RE_API_TOKEN";

type Tokens = BTreeMap<String, String>;

static HANDED: OnceLock<Tokens> = OnceLock::new();

/// Every variable that may carry a token under `cfg`: the server's and each provider's
/// `token_env`.
pub fn names(cfg: &crate::config::Config) -> Vec<String> {
    let mut v = vec![SERVER_TOKEN.to_string()];
    v.extend(cfg.providers.iter().map(|p| p.token_env.clone()));
    v.retain(|n| !n.is_empty());
    v.sort();
    v.dedup();
    v
}

/// The line to send for `names`, newline included; `None` when none of them is set.
pub(crate) fn line(names: &[String], lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
    let set: Tokens = names
        .iter()
        .filter_map(|n| Some((n.clone(), lookup(n)?)))
        .collect();
    if set.is_empty() {
        return None;
    }
    Some(format!("{}\n", serde_json::json!(set)))
}

/// Read the hand-over line and keep it for [`var`]. The rest of `stdin` is left unread.
pub(crate) fn receive(stdin: &mut impl BufRead) -> Result<()> {
    HANDED
        .set(parse(stdin)?)
        .map_err(|_| anyhow!("tokens were already handed over"))
}

/// Errors never quote the line: it holds tokens.
fn parse(stdin: &mut impl BufRead) -> Result<Tokens> {
    let mut l = String::new();
    stdin
        .read_line(&mut l)
        .context("reading the token line from stdin")?;
    serde_json::from_str(&l).map_err(|_| anyhow!("the token line on stdin is not valid"))
}

/// A token variable: handed over by the parent, else from the environment.
pub fn var(name: &str) -> Option<String> {
    let handed = HANDED.get().and_then(|t| t.get(name).cloned());
    handed.or_else(|| std::env::var(name).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_round_trips_and_leaves_the_prompt() {
        let names = ["A".to_string(), "B".into(), "UNSET".into()];
        let sent = line(&names, |n| match n {
            "A" => Some("tok\n\"quoted\"".into()),
            "B" => Some(String::new()),
            _ => None,
        })
        .unwrap();
        assert_eq!(sent.matches('\n').count(), 1, "one line: {sent:?}");
        let input = format!("{sent}the prompt\nline 2");
        let mut r = input.as_bytes();
        let got = parse(&mut r).unwrap();
        assert_eq!(got["A"], "tok\n\"quoted\"");
        assert_eq!(got["B"], "", "set but empty stays set");
        assert!(!got.contains_key("UNSET"));
        assert_eq!(r, b"the prompt\nline 2");
        assert!(line(&["UNSET".into()], |_| None).is_none());
    }

    /// Why stdin is a socket: through /proc a pipe opens for a same-user process (the
    /// control), a socket does not.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_socket_cannot_be_opened_through_proc_as_a_pipe_can() {
        use std::os::fd::AsRawFd;
        let open = |fd: i32| std::fs::File::open(format!("/proc/self/fd/{fd}"));
        let mut cat = std::process::Command::new("cat")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pipe = cat.stdout.take().unwrap();
        assert!(open(pipe.as_raw_fd()).is_ok(), "control");
        cat.wait().unwrap();
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        let e = open(a.as_raw_fd()).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::ENXIO), "{e}");
    }

    #[test]
    fn a_bad_line_is_refused_without_quoting_it() {
        for bad in [
            "",
            "sk-secret-0451\n",
            "{\"A\": \"sk-secret-0451\"\n",
            "[\"sk-secret-0451\"]\n",
        ] {
            let e = format!("{:#}", parse(&mut bad.as_bytes()).unwrap_err());
            assert!(!e.contains("0451"), "{e}");
        }
    }

    #[test]
    fn names_are_the_server_token_and_every_token_env_once() {
        let mut cfg = crate::config::Config::default();
        for env in ["KEY_B", "", "KEY_B", "KEY_A"] {
            let p = crate::provider::ProviderConfig {
                token_env: env.into(),
                ..Default::default()
            };
            cfg.providers.push(p);
        }
        assert_eq!(names(&cfg), ["KEY_A", "KEY_B", SERVER_TOKEN]);
    }
}

//! Library surface of `re`: the modules the binary is built from, exposed so
//! integration tests (`tests/`) can drive them directly.

pub mod agent;
pub mod agents;
pub mod channel;
pub mod config;
pub mod confined;
pub mod copilot;
pub mod diff;
pub mod eval;
pub mod exec;
pub mod exec_prompt;
pub mod handover;
pub mod harden;
pub mod llmster;
pub mod lsp;
pub mod mcp;
pub mod mcp_serve;
pub mod openai;
pub mod project_notes;
pub mod provider;
pub mod session;
pub mod tls;
pub mod tools;
pub mod tui;
pub mod worker;

/// Lock a mutex, recovering from poisoning instead of panicking. `re` treats poisoned
/// locks as "the data was mid-update but is still usable" — every guarded structure
/// (LSP progress maps, the agent's LLM client) degrades gracefully rather than
/// corrupting invariants, so a panic elsewhere should not take down the whole app.
pub(crate) fn lock_unpoisoned<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The `--version` text: the crate version, plus the commit when the build set one
/// (`RE_BUILD_SHA`, read at compile time, so no git call during the build and two builds of
/// one commit with the same value stay identical). Only a hex value is shown.
pub fn version_line(sha: Option<&str>) -> String {
    let v = env!("CARGO_PKG_VERSION");
    match sha.map(str::trim) {
        Some(s) if !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) => {
            format!("{v} ({s})")
        }
        _ => v.to_string(),
    }
}

#[cfg(test)]
mod version_tests {
    use super::version_line;

    #[test]
    fn the_version_line_carries_a_build_commit_when_one_is_set() {
        let v = env!("CARGO_PKG_VERSION");
        assert_eq!(version_line(None), v);
        assert_eq!(version_line(Some("")), v);
        assert_eq!(
            version_line(Some("0bac1d8f00ddeadbeef")),
            format!("{v} (0bac1d8f00ddeadbeef)")
        );
        assert_eq!(version_line(Some("main; rm -rf")), v);
    }
}

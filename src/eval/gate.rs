//! Checking a worker's diagnosis of a red CI run before anyone relies on it.
//!
//! Each check is mechanical: it reads the answer and the evidence the worker was given, and
//! passes or fails with a one-line detail. A failed check's [`Signature`] feeds the retry
//! [`super::signature::Ladder`].
//!
//! - `answered`: the answer is not empty.
//! - `length`: it fits in `max_chars`.
//! - `quotes_exist`: every line it quotes from the log (in a fenced block, or after `> `) is a
//!   whole line of the log (both trimmed), so a quote can be neither made up nor cut to a
//!   fragment that matches anywhere.
//! - `names_step`: it names at least one of the run's failing steps.
//! - `expected`: when the evidence names a known cause, the answer mentions one of its terms
//!   (case ignored). This one scores against ground truth; it is left out without one.

use serde::Serialize;

use super::signature::Signature;

/// What the worker was shown, and what is known about the run.
#[derive(Debug, Clone, Default)]
pub struct Evidence {
    /// The scrubbed log the worker read.
    pub log: String,
    /// The names of the steps that failed in the run.
    pub failing_steps: Vec<String>,
    /// Terms any of which a correct diagnosis mentions; empty when the cause is not known.
    pub expect_any: Vec<String>,
}

/// One check's result.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CheckResult {
    pub name: String,
    pub passed: bool,
    pub detail: String,
}

/// All checks of one answer; it passed when every check did.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GateReport {
    pub passed: bool,
    pub checks: Vec<CheckResult>,
}

impl GateReport {
    fn of(checks: Vec<CheckResult>) -> Self {
        Self {
            passed: checks.iter().all(|c| c.passed),
            checks,
        }
    }

    /// The signature of each failed check.
    pub fn signatures(&self) -> Vec<Signature> {
        self.checks
            .iter()
            .filter(|c| !c.passed)
            .map(|c| Signature::of(&c.name, &c.detail))
            .collect()
    }
}

/// The most characters of a check's detail: it can hold a line the model wrote.
const MAX_DETAIL: usize = 200;

fn result(name: &str, passed: bool, detail: impl Into<String>) -> CheckResult {
    CheckResult {
        name: name.into(),
        passed,
        detail: detail.into().chars().take(MAX_DETAIL).collect(),
    }
}

/// Run every check on `answer`.
pub fn check_diagnosis(answer: &str, ev: &Evidence, max_chars: usize) -> GateReport {
    let chars = answer.chars().count();
    let mut checks = vec![
        result("answered", !answer.trim().is_empty(), "the answer is empty"),
        result(
            "length",
            chars <= max_chars,
            format!("{chars} characters, at most {max_chars}"),
        ),
        quotes_exist(answer, &ev.log),
        names_step(answer, &ev.failing_steps),
    ];
    if !ev.expect_any.is_empty() {
        let lower = answer.to_lowercase();
        let hit = ev
            .expect_any
            .iter()
            .find(|t| lower.contains(&t.to_lowercase()));
        checks.push(result(
            "expected",
            hit.is_some(),
            match hit {
                Some(t) => format!("mentions {t:?}"),
                None => "mentions none of the known cause's terms".into(),
            },
        ));
    }
    GateReport::of(checks)
}

/// The lines `answer` quotes: lines inside fenced blocks, and lines after `> `. Blank lines
/// do not count.
pub fn quoted_lines(answer: &str) -> Vec<&str> {
    let mut fenced = false;
    let mut out = Vec::new();
    for line in answer.lines() {
        if is_fence(line) {
            fenced = !fenced;
            continue;
        }
        let quoted = if fenced {
            Some(line)
        } else {
            line.trim_start().strip_prefix("> ")
        };
        if let Some(q) = quoted.map(str::trim).filter(|q| !q.is_empty()) {
            out.push(q);
        }
    }
    out
}

/// A line that opens or closes a block, and does not do both.
fn is_fence(line: &str) -> bool {
    let rest = line.trim_start().strip_prefix("```");
    rest.is_some_and(|r| !r.contains("```"))
}

/// `line` without list, quote and code marks around it, and whether a quote mark was one.
fn unmarked(line: &str) -> (&str, bool) {
    let list = |c: char| c.is_whitespace() || matches!(c, '-' | '*');
    let mut rest = line.trim_start_matches(list);
    let number = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    if number.len() < rest.len() && number.starts_with(['.', ')']) {
        rest = number[1..].trim_start_matches(list);
    }
    let quoted = rest.starts_with('>');
    let marks = |c: char| c.is_whitespace() || matches!(c, '>' | '`');
    (rest.trim_matches(marks), quoted)
}

/// `answer` without the lines it quotes: those after a `>`, and those that are a whole line of
/// `log` however they are marked. A log line inside a sentence of the model's own stays.
pub fn without_quotes(answer: &str, log: &str) -> String {
    let log: std::collections::HashSet<&str> = log.lines().map(|l| unmarked(l).0).collect();
    let own = answer.lines().filter(|line| {
        let (text, quoted) = unmarked(line);
        text.is_empty() || !(quoted || log.contains(text))
    });
    let own: Vec<&str> = own.filter(|l| !is_fence(l)).collect();
    own.join("\n").trim().to_string()
}

fn quotes_exist(answer: &str, log: &str) -> CheckResult {
    let quotes = quoted_lines(answer);
    let lines: std::collections::HashSet<&str> = log.lines().map(str::trim).collect();
    let missing: Vec<&str> = quotes
        .iter()
        .copied()
        .filter(|q| !lines.contains(q))
        .collect();
    match missing.first() {
        None => result(
            "quotes_exist",
            true,
            format!("{} quoted lines found", quotes.len()),
        ),
        Some(q) => result(
            "quotes_exist",
            false,
            format!(
                "{} of {} quoted lines are not in the log, first: {q}",
                missing.len(),
                quotes.len()
            ),
        ),
    }
}

fn names_step(answer: &str, steps: &[String]) -> CheckResult {
    match steps.iter().find(|s| answer.contains(s.as_str())) {
        Some(s) => result("names_step", true, format!("names {s:?}")),
        None if steps.is_empty() => result("names_step", false, "the run names no failing step"),
        None => result("names_step", false, "names none of the failing steps"),
    }
}

#[cfg(test)]
#[path = "gate_tests.rs"]
mod tests;

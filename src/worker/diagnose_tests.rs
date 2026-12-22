use super::*;
use crate::worker::fetch::JobLog;

fn fetched() -> Fetched {
    Fetched {
        repo: "o/r".into(),
        run_id: 7,
        attempt: 2,
        head_sha: "abc".into(),
        jobs: vec![JobLog {
            name: "test".into(),
            failing_steps: vec!["Run tests".into()],
            log: "start\n  error: boom\nend\n".into(),
        }],
        scrubbed: Counts::default(),
    }
}

fn of(status: Status, answer: &str) -> Diagnosis {
    record(&fetched(), (status, answer, None), (1, None))
}

#[test]
fn a_quoted_diagnosis_is_supported_and_bound_to_its_run() {
    let d = of(Status::Done, "Run tests: it broke.\n> error: boom");
    assert_eq!(d.status, Standing::Supported, "{:?}", d.gate);
    assert_eq!((d.run_id, d.attempt, d.head_sha.as_str()), (7, 2, "abc"));
    let quote = Quote {
        job: "test".into(),
        line_no: 2,
        text: "error: boom".into(),
    };
    assert_eq!(d.evidence, [quote]);
    assert!(d.untrusted);
}

#[test]
fn a_made_up_or_missing_quote_is_unsupported() {
    for answer in ["Run tests.\n> error: other", "Run tests: it broke."] {
        assert_eq!(of(Status::Done, answer).status, Standing::Unsupported);
    }
}

#[test]
fn a_long_answer_is_cut_and_unsupported() {
    let long = format!("Run tests\n> error: boom\n{}", "x".repeat(MAX_ANSWER));
    let d = of(Status::Done, &long);
    assert_eq!(d.root_cause.chars().count(), MAX_ANSWER);
    assert_eq!(d.status, Standing::Unsupported);
}

#[test]
fn a_worker_that_did_not_finish_is_never_supported() {
    let of = |status| of(status, "Run tests\n> error: boom").status;
    assert_eq!(of(Status::Incomplete), Standing::Unfinished);
    assert_eq!(of(Status::Failed), Standing::Failed);
}

/// Only the worker's own steps or time make it `Incomplete`. Tokens and money are what the
/// whole eval has left, and a stop is the parent's.
#[test]
fn only_its_own_steps_or_time_leave_a_worker_unfinished() {
    let end = |budget: &str, stopped: Option<&str>, spent: Option<&str>| {
        let report = Report {
            name: "w".into(),
            status: Status::Incomplete,
            branch: None,
            commit: None,
            stat: String::new(),
            answer: None,
            error: None,
            exit_code: Some(3),
            stopped: stopped.map(String::from),
            budget: Some(budget.into()),
            forwarded: 1,
            refused: 0,
            left_worktree: None,
            cost: Some(Cost {
                input_tokens: 0,
                output_tokens: 0,
                spent_micro: 0,
                cap_micro: 1,
                spent: spent.map(String::from),
            }),
        };
        ended(&report)
    };
    assert_eq!(end("max_steps", None, None).0, Status::Incomplete);
    assert_eq!(end("timeout", None, None).0, Status::Incomplete);
    for (got, why) in [
        (end("max_tokens", None, None), "max_tokens"),
        (end("max_steps", None, Some("no usage")), "no usage"),
        (end("timeout", Some("no progress"), None), "no progress"),
        (end("stopped", None, None), "stopped"),
    ] {
        assert_eq!(got, (Status::Failed, Some(why.into())));
    }
}

#[test]
fn an_error_names_no_user() {
    let error = "worker profile does not deny: read /home/alice/.config/tok".to_string();
    let d = record(&fetched(), (Status::Failed, "", Some(error)), (0, None));
    let shown = serde_json::to_string(&d).unwrap();
    assert!(!shown.contains("alice"), "{shown}");
}

#[test]
fn nothing_a_model_wrote_gets_past_the_length_limits() {
    let long = "x".repeat(50_000);
    let answer = format!("Run tests\n> {long}\n{}", "> error: boom\n".repeat(5_000));
    let d = record(&fetched(), (Status::Done, &answer, Some(long)), (1, None));
    let size = serde_json::to_string(&d).unwrap().len();
    assert!(size < 4 * MAX_ANSWER, "{size}");
}

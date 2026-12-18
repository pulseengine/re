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
    assert!(d.root_cause_untrusted);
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
fn a_worker_that_did_not_finish_is_failed() {
    let d = of(Status::Incomplete, "Run tests\n> error: boom");
    assert_eq!(d.status, Standing::Failed);
}

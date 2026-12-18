use super::*;

#[test]
fn under_half_agreement_retires_the_worker_and_half_does_not() {
    assert!(Score::of(2, 5).retire);
    assert!(Score::of(0, 1).retire);
    assert!(!Score::of(3, 6).retire);
}

#[test]
fn only_a_loopback_provider_is_free_to_run() {
    for url in ["http://127.0.0.1:9", "http://localhost:1", "http://[::1]:2"] {
        assert!(is_local(url), "{url}");
    }
    for url in [
        "https://api.example.com",
        "http://localhost.example.com",
        "http://127.0.0.1@example.com",
        "",
    ] {
        assert!(!is_local(url), "{url}");
    }
}

#[test]
fn the_committed_corpus_is_readable_and_has_five_to_ten_cases() {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("eval/cases.yaml");
    let cases: Cases = rivet_yaml::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    assert!((5..=10).contains(&cases.cases.len()));
}

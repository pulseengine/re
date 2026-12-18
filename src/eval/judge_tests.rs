use super::*;

fn chat(content: &str) -> String {
    json!({"choices": [{"message": {"content": content}}]}).to_string()
}

#[test]
fn a_verdict_is_read_with_and_without_a_fence() {
    let plain = r#"{"verdict": "agree", "reason": "same cause"}"#;
    for text in [plain.to_string(), format!("```json\n{plain}\n```")] {
        assert_eq!(parse(&chat(&text)).unwrap().verdict, Agreement::Agree);
    }
}

#[test]
fn anything_but_a_verdict_is_an_error() {
    for text in ["I agree.", r#"{"verdict": "maybe", "reason": "x"}"#, ""] {
        assert!(parse(&chat(text)).is_err(), "{text}");
    }
}

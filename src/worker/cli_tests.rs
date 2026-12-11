use super::*;
use crate::provider::ProviderConfig;

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("re-wcli-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

const TASK: &str = r#"
name = "t1"
repo = "/w/repo"
workers_dir = "/w/workers"
prompt_file = "prompt.md"
provider = "mistral"
zwinger = "/usr/local/bin/zwinger"
tools = ["read", "search"]
"#;

fn config() -> crate::config::Config {
    crate::config::Config {
        providers: vec![ProviderConfig {
            name: "mistral".into(),
            url: "https://api.example.invalid/".into(),
            model: "small".into(),
            top_k: false,
            reasoning_effort: false,
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn task_at(d: &Path, text: &str) -> Result<Task> {
    let p = d.join("task.toml");
    std::fs::write(&p, text).unwrap();
    load(&p)
}

#[test]
fn a_task_becomes_a_spec_with_the_provider_its_caps_and_the_defaults() {
    let d = dir("spec");
    std::fs::write(d.join("prompt.md"), "why is CI red?\n").unwrap();
    let task = task_at(&d, TASK).unwrap();
    let s = spec(task, &d, &config(), PathBuf::from("/opt/re")).unwrap();
    assert_eq!(
        s.upstream.url,
        "https://api.example.invalid/v1/chat/completions"
    );
    assert_eq!(s.upstream.model, "small");
    assert_eq!(s.upstream.token, "", "no token_env or token_file: no token");
    assert!(!s.upstream.caps.top_k && !s.upstream.caps.reasoning_effort);
    assert_eq!(
        (s.base.as_str(), s.max_steps, s.upstream.max_requests),
        ("main", 20, 20)
    );
    assert_eq!(s.prompt, "why is CI red?\n");
    assert_eq!(s.no_progress, Duration::from_secs(120));
    assert_eq!(s.re_bin, PathBuf::from("/opt/re"));
}

#[test]
fn the_task_model_overrides_the_providers() {
    let d = dir("model");
    std::fs::write(d.join("prompt.md"), "x").unwrap();
    let task = task_at(&d, &format!("{TASK}model = \"large\"\n")).unwrap();
    let s = spec(task, &d, &config(), PathBuf::from("/opt/re")).unwrap();
    assert_eq!(s.upstream.model, "large");
}

#[test]
fn bad_task_files_are_refused() {
    let d = dir("bad");
    let e = task_at(&d, &format!("{TASK}url = \"http://x\"\n")).unwrap_err();
    assert!(format!("{e:#}").contains("unknown field"), "{e:#}");
    let e = task_at(&d, &TASK.replace("\"/w/repo\"", "\"repo\"")).unwrap_err();
    assert!(
        e.to_string().contains("repo must be an absolute path"),
        "{e}"
    );
    let e = task_at(&d, &format!("{TASK}max_requests = 0\n")).unwrap_err();
    assert!(e.to_string().contains("at least 1"), "{e}");
}

#[test]
fn a_missing_provider_or_an_empty_prompt_is_refused() {
    let d = dir("refs");
    std::fs::write(d.join("prompt.md"), " \n").unwrap();
    let task = task_at(&d, TASK).unwrap();
    let e = spec(task, &d, &config(), PathBuf::new()).err().unwrap();
    assert!(e.to_string().contains("is empty"), "{e}");
    let task = task_at(&d, &TASK.replace("\"mistral\"", "\"other\"")).unwrap();
    let e = spec(task, &d, &config(), PathBuf::new()).err().unwrap();
    assert!(e.to_string().contains("no provider named other"), "{e}");
}

#[test]
fn exit_codes_follow_the_status() {
    assert_eq!(exit_code(Status::Done), 0);
    assert_eq!(exit_code(Status::Incomplete), 3);
    assert_eq!(exit_code(Status::Failed), 1);
}

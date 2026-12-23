use super::*;
use crate::provider::ProviderConfig;

/// A test directory, removed when the test ends.
struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl std::ops::Deref for Dir {
    type Target = PathBuf;
    fn deref(&self) -> &PathBuf {
        &self.0
    }
}

fn dir(tag: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("re-wcli-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

const TASK: &str = r#"
name: t1
repo: /w/repo
workers_dir: /w/workers
prompt_file: prompt.md
provider: mistral
zwinger: /usr/local/bin/zwinger
tools: [read, search]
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
    let p = d.join("task.yaml");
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
    let task = task_at(&d, &format!("{TASK}model: large\n")).unwrap();
    let s = spec(task, &d, &config(), PathBuf::from("/opt/re")).unwrap();
    assert_eq!(s.upstream.model, "large");
}

#[test]
fn bad_task_files_are_refused() {
    let d = dir("bad");
    let e = task_at(&d, &format!("{TASK}url: http://x\n")).unwrap_err();
    assert!(format!("{e:#}").contains("unknown field"), "{e:#}");
    let e = task_at(&d, &TASK.replace("repo: /w/repo", "repo: repo")).unwrap_err();
    assert!(
        e.to_string().contains("repo must be an absolute path"),
        "{e}"
    );
    let e = task_at(&d, &format!("{TASK}max_requests: 0\n")).unwrap_err();
    assert!(e.to_string().contains("at least 1"), "{e}");
}

#[test]
fn a_missing_provider_or_an_empty_prompt_is_refused() {
    let d = dir("refs");
    std::fs::write(d.join("prompt.md"), " \n").unwrap();
    let task = task_at(&d, TASK).unwrap();
    let e = spec(task, &d, &config(), PathBuf::new()).err().unwrap();
    assert!(e.to_string().contains("is empty"), "{e}");
    let task = task_at(&d, &TASK.replace("provider: mistral", "provider: other")).unwrap();
    let e = spec(task, &d, &config(), PathBuf::new()).err().unwrap();
    assert!(e.to_string().contains("no provider named other"), "{e}");
}

#[test]
fn exit_codes_follow_the_status() {
    assert_eq!(exit_code(Status::Done), 0);
    assert_eq!(exit_code(Status::Incomplete), 3);
    assert_eq!(exit_code(Status::Failed), 1);
}

#[test]
fn the_task_file_is_yaml_1_2_with_no_duplicate_keys() {
    let d = dir("yaml12");
    // YAML 1.1 would read `no` as false; 1.2 keeps it a string, here the branch name.
    let task = task_at(&d, &TASK.replace("name: t1", "name: no")).unwrap();
    assert_eq!(task.name, "no");
    let e = task_at(&d, &format!("{TASK}name: again\n")).unwrap_err();
    assert!(
        format!("{e:#}").to_lowercase().contains("duplicate"),
        "{e:#}"
    );
}

#[test]
fn the_token_file_is_a_secret_the_worker_is_denied() {
    let d = dir("secret");
    std::fs::write(d.join("prompt.md"), "x").unwrap();
    std::fs::write(d.join("tok"), "t0k\n").unwrap();
    let mut cfg = config();
    cfg.providers[0].token_file = d.join("tok").display().to_string();
    let task = task_at(&d, TASK).unwrap();
    let s = spec(task, &d, &cfg, PathBuf::new()).unwrap();
    assert_eq!(s.upstream.token, "t0k");
    assert_eq!(s.secrets, vec![d.join("tok")]);
    let task = task_at(&d, TASK).unwrap();
    assert!(
        spec(task, &d, &config(), PathBuf::new())
            .unwrap()
            .secrets
            .is_empty()
    );
}

/// Every configured provider's token file is denied, not only the task's, and a linked token
/// file is denied under the path it points to as well.
#[cfg(unix)]
#[test]
fn every_providers_token_file_is_denied_also_behind_a_link() {
    let d = dir("secrets-all");
    std::fs::write(d.join("prompt.md"), "x").unwrap();
    std::fs::write(d.join("real-tok"), "other\n").unwrap();
    let link = d.join("link-tok");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(d.join("real-tok"), &link).unwrap();
    let mut cfg = config();
    let mut other = cfg.providers[0].clone();
    other.name = "other".into();
    other.token_file = link.display().to_string();
    cfg.providers.push(other);
    let task = task_at(&d, TASK).unwrap();
    let s = spec(task, &d, &cfg, PathBuf::new()).unwrap();
    assert!(s.secrets.contains(&link), "{:?}", s.secrets);
    let real = d.join("real-tok").canonicalize().unwrap();
    assert!(s.secrets.contains(&real), "{:?}", s.secrets);
}

const PRICES: &str = "currency: EUR\nprices:\n  - provider: mistral\n    model: small\n    input_per_mtok: 0.1\n    output_per_mtok: 0.3\n";

fn metered_spec(tag: &str, extra: &str, cfg: crate::config::Config) -> Result<Spec> {
    let d = dir(tag);
    std::fs::write(d.join("prompt.md"), "x").unwrap();
    std::fs::write(d.join("prices.yaml"), PRICES).unwrap();
    let task = task_at(&d, &format!("{TASK}{extra}"))?;
    spec(task, &d, &cfg, PathBuf::new())
}

#[test]
fn a_cost_cap_takes_its_price_from_the_table() {
    let s = metered_spec(
        "cost",
        "prices_file: prices.yaml\nmax_cost: 0.5\n",
        config(),
    )
    .unwrap();
    let m = s.upstream.meter.expect("a meter");
    assert_eq!(m.cap_micro, 500_000);
    assert_eq!(m.price.output_per_mtok, 0.3);
    let s = metered_spec("nocost", "", config()).unwrap();
    assert!(s.upstream.meter.is_none());
}

#[test]
fn a_cost_cap_without_a_known_price_or_usage_is_refused() {
    let both = "prices_file: prices.yaml\nmax_cost: 0.5\n";
    let cases = [
        (
            "unpriced",
            format!("{both}model: large\n"),
            config(),
            "no price for mistral/large",
        ),
        (
            "noprices",
            "max_cost: 0.5\n".into(),
            config(),
            "needs prices_file",
        ),
        (
            "nocap",
            "prices_file: prices.yaml\n".into(),
            config(),
            "without max_cost",
        ),
        ("zero", both.replace("0.5", "0"), config(), "above zero"),
    ];
    for (tag, extra, cfg, want) in cases {
        let e = metered_spec(tag, &extra, cfg).err().expect(tag);
        assert!(format!("{e:#}").contains(want), "{tag}: {e:#}");
    }
    let mut cfg = config();
    cfg.providers[0].stream_usage = false;
    let e = metered_spec("nousage", both, cfg).err().unwrap();
    assert!(format!("{e:#}").contains("reports no usage"), "{e:#}");
}

/// The task's deny list joins the token files. An entry that names no single existing path is
/// refused by name.
#[test]
fn a_deny_entry_names_one_existing_path() {
    let d = dir("denylist");
    std::fs::write(d.join("prompt.md"), "x").unwrap();
    std::fs::create_dir_all(d.join("lock")).unwrap();
    std::fs::create_dir_all(d.join("odd[1]")).unwrap();
    let with = |entry: &str| {
        let task = task_at(&d, &format!("{TASK}deny: ['{entry}']\n")).unwrap();
        spec(task, &d, &config(), PathBuf::new())
    };
    let at = |name: &str| d.join(name).display().to_string();
    assert_eq!(with(&at("lock")).unwrap().secrets, vec![d.join("lock")]);
    // `src` exists relative to the test's working directory, so only the check refuses it.
    for (entry, why) in [
        ("src".to_string(), "is not an absolute path"),
        (at("lokc"), "does not exist"),
        (at("prompt.md/x"), "does not exist"),
        (at("lo*"), "is a pattern"),
        (at("loc?"), "is a pattern"),
        (at("{lock}"), "is a pattern"),
        (at("odd[1]"), "is a pattern"),
        (at("lock/../lock"), "has a `..`"),
    ] {
        let e = with(&entry).err().unwrap().to_string();
        assert!(e.contains(&entry) && e.contains(why), "{e}");
    }
}

/// Every provider's token file has to exist, the task's own and any other.
#[test]
fn a_bad_token_file_is_refused_by_its_provider_not_its_path() {
    let d = dir("other-token");
    std::fs::write(d.join("prompt.md"), "x").unwrap();
    let long = "made-up-token".repeat(40);
    let cases = [
        ("made-up-token", "does not exist"),
        ("made-up-token*", "is a pattern"),
        ("../made-up-token", "has a `..`"),
        (long.as_str(), "does not exist"),
        ("made-up\0token", "does not exist"),
    ];
    for (its_own, (file, why)) in [true, false]
        .into_iter()
        .flat_map(|o| cases.map(|c| (o, c)))
    {
        let mut cfg = config();
        let mut bad = cfg.providers[0].clone();
        bad.token_file = file.into();
        if its_own {
            cfg.providers[0] = bad;
        } else {
            bad.name = "other".into();
            cfg.providers.push(bad);
        }
        let task = task_at(&d, TASK).unwrap();
        let e = spec(task, &d, &cfg, PathBuf::new()).err().unwrap();
        let name = if its_own {
            &cfg.providers[0].name
        } else {
            "other"
        };
        let e = format!("{e:#}");
        assert!(
            e.contains(&format!("provider {name}: token_file {why}")),
            "{e}"
        );
        assert!(!e.contains("made-up"), "{e}");
    }
}

/// "Not allowed to look" is not "missing": such an entry stays in the list.
#[cfg(unix)]
#[test]
fn a_denied_path_this_user_cannot_look_at_stays() {
    use std::os::unix::fs::PermissionsExt;
    let d = dir("unseen");
    std::fs::write(d.join("prompt.md"), "x").unwrap();
    let shut = d.join("shut");
    let mode = |m| std::fs::set_permissions(&shut, PermissionsExt::from_mode(m)).unwrap();
    std::fs::create_dir_all(&shut).unwrap();
    mode(0o000);
    let entry = shut.join("key");
    let unseen = entry
        .metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied);
    let deny = format!("{TASK}deny: ['{}']\n", entry.display());
    let s = spec(task_at(&d, &deny).unwrap(), &d, &config(), PathBuf::new());
    mode(0o700);
    // Root may look everywhere: there the entry is just missing.
    match s {
        Ok(s) => assert!(unseen && s.secrets == vec![entry]),
        Err(e) => assert!(!unseen, "{e}"),
    }
}

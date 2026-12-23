use super::*;

fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("re-confined-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn session(base: &Path) -> Session {
    Session {
        source: base.join("it's mine"),
        dir: base.join("s"),
        work: base.join("s/work"),
        name: "s-mine-1-2".into(),
        re_bin: "/opt/re/re".into(),
        zwinger: "/opt/zwinger/zwinger".into(),
        port: 1234,
        home: base.join("home"),
        cargo_config: true,
        key_files: Vec::new(),
    }
}

fn sh(at: &Path, script: &str) -> String {
    let mut cmd = std::process::Command::new("/bin/sh");
    let out = cmd
        .args(["-ec", script])
        .current_dir(at)
        .envs(GIT_ENV.iter().copied());
    let out = out.output().unwrap();
    assert!(
        out.status.success(),
        "{script}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn the_clone_shares_nothing_with_the_users_repository() {
    use std::os::unix::fs::MetadataExt;
    let base = tmp("clone");
    let s = session(&base);
    for d in [&s.source, &s.work] {
        std::fs::create_dir_all(d).unwrap();
    }
    assert!(top(&s.source).is_err(), "not a repository");
    sh(&s.source, "git init -q; mkdir sub");
    assert!(top(&s.source).is_err(), "no commit");
    sh(
        &s.source,
        "echo .env > .gitignore; git add .; git commit -qm one; echo x > .env; echo y > new",
    );
    assert_eq!(top(&s.source.join("sub")).unwrap(), s.source);

    clone(&s).unwrap();
    assert!(s.work.join(".gitignore").exists());
    assert!(!s.work.join(".env").exists() && !s.work.join("new").exists());
    assert_eq!(
        sh(
            &s.work,
            "git remote; cat .git/objects/info/alternates 2>&1 || true"
        )
        .lines()
        .count(),
        1
    );
    assert!(!sh(&s.work, "cat .git/config").contains("mine"));
    let files = sh(&s.work, "find .git/objects -type f");
    assert!(files.lines().count() > 0);
    for f in files.lines() {
        assert_eq!(
            s.work.join(f).metadata().unwrap().nlink(),
            1,
            "{f} is a hard link"
        );
    }
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn the_printed_commands_bring_the_work_and_change_nothing_else() {
    let base = tmp("fetch");
    let s = session(&base);
    for d in [&s.source, &s.work] {
        std::fs::create_dir_all(d).unwrap();
    }
    sh(
        &s.source,
        "git init -q; echo one > a; git add .; git commit -qm one",
    );
    clone(&s).unwrap();
    let rest = COMMIT_REST.replace("$0", &s.name);
    // The agent may work on a branch of its own; re's still gets everything.
    sh(
        &s.work,
        "echo two > a; git commit -qam two; git checkout -qb other; echo three > b",
    );
    sh(&s.work, &rest);
    sh(&s.work, &rest); // nothing left: no error
    let before = sh(&s.source, "git rev-parse HEAD; git status --porcelain");
    let text = farewell(&s);
    let lines: Vec<&str> = text.lines().filter_map(|l| l.strip_prefix("  ")).collect();
    assert_eq!(lines.len(), 4, "{text}");
    let diff = sh(
        &base,
        &lines.join(
            "
",
        ),
    );
    assert!(diff.contains("+two") && diff.contains("+three"), "{diff}");
    assert_eq!(
        sh(&s.source, "git rev-parse HEAD; git status --porcelain"),
        before
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn a_session_gets_a_folder_no_other_had() {
    let base = tmp("folders");
    let (dir, work) = folders(&base, "s-1", false).unwrap();
    assert_eq!(work, dir.join("work"));
    assert!(folders(&base, "s-1", false).is_err());
    folders(&base, "check", true).unwrap();
    folders(&base, "check", true).unwrap();
    let name = session_name(Path::new("/x/a b;c.d"));
    assert!(name.starts_with("re-a-b-c-d-"), "{name}");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn only_a_plain_address_of_a_server_on_this_machine_is_accepted() {
    for ok in [
        "http://127.0.0.1:1234",
        "http://localhost:8080",
        "http://[::1]:9000",
    ] {
        assert_eq!(local_server(ok).unwrap(), ok);
        assert_eq!(local_server(&format!(" {ok}/ ")).unwrap(), ok);
    }
    for bad in [
        "https://api.example.com",
        "https://127.0.0.1:1234",
        "http://api.example.com:1234",
        "http://127.0.0.1.example.com:1234",
        "http://127.0.0.1@example.com:1234",
        "http://user:made-up@127.0.0.1:1234",
        "http://127.0.0.1:1234/?key=made-up",
        "http://127.0.0.1:1234/sub",
        "http://127.0.0.1",
        "",
    ] {
        assert!(local_server(bad).is_err(), "{bad}");
    }
}

#[test]
fn the_session_config_holds_no_secret_and_starts_no_program() {
    let text = r#"
[server]
url = "http://SECRET-0@127.0.0.1:1234"
api_token = "SECRET-1"
[model]
name = "m"
[agent]
allow_tools = ["read", "bash", "web_fetch", "web_search"]
[[mcp]]
name = "x"
command = "SECRET-2"
env = { K = "SECRET-3" }
[copilot]
enabled = true
token = "SECRET-4"
[lsp.commands]
rs = { command = "SECRET-5" }
[[provider]]
name = "p"
url = "https://api.example.com"
model = "m"
token_env = "SECRET-6"
"#;
    let cfg: Config = toml::from_str(text).unwrap();
    let made = session_config(&cfg, 4711);
    let out = toml::to_string(&made).unwrap();
    assert!(!out.contains("SECRET"), "{out}");
    assert!(!made.copilot.enabled);
    assert_eq!(made.model.name, "m");
    assert_eq!(made.server.url, "http://127.0.0.1:4711");
    assert_eq!(made.agent.allow_tools, ["read", "bash"]);
}

#[test]
fn the_profile_writes_in_the_clone_and_reaches_one_port() {
    let s = session(Path::new("/base"));
    let text = render(&s).unwrap();
    let line = |key: &str| {
        let l = text.lines().find(|l| l.trim_start().starts_with(key));
        l.unwrap_or_else(|| panic!("no {key} in {text}")).trim()
    };
    assert_eq!(line("write:"), "write: [\"/base/s/work\", \"/dev/null\"]");
    assert_eq!(line("read:"), "read: [\"/opt/re/re\", \"/base/s\"]");
    assert_eq!(line("mode:"), "mode: none");
    let port = "allow_loopback_ports: [1234]";
    assert_eq!(line("allow_loopback_ports:"), port);
    assert!(line("deny_read:").contains("\"~/.ssh\""));
    assert!(!text.contains("mine"), "{text}");
}

#[test]
fn no_token_variable_is_inherited() {
    for k in KEEP_ENV {
        let k = k.to_ascii_uppercase();
        for word in ["TOKEN", "KEY", "SECRET", "SOCK", "PROXY"] {
            assert!(!k.contains(word), "{k}");
        }
    }
}

#[test]
fn every_denied_path_is_in_the_profile() {
    let mut s = session(Path::new("/base"));
    s.cargo_config = false;
    s.key_files = vec!["/keys/one".into(), "/keys/two".into()];
    let text = render(&s).unwrap();
    let deny = text.lines().find(|l| l.starts_with("deny_read:")).unwrap();
    for key in &s.key_files {
        assert!(deny.contains(&profile::quote(key).unwrap()), "{deny}");
    }
    for p in profile::DENY_READ
        .iter()
        .chain(DENY_FILES)
        .chain([&CARGO_CONFIG])
    {
        assert!(deny.contains(&format!("\"{p}\"")), "{p}: {deny}");
        assert_eq!(text.matches(&format!("\"{p}\"")).count(), 1, "{p}: {text}");
    }
}

#[test]
fn a_cargo_config_that_may_hold_a_login_is_not_plain() {
    let base = tmp("cargo");
    let file = base.join("config.toml");
    assert!(plain(&file), "missing");
    for (text, want) in [
        (
            "[build]\njobs = 2\n[net]\ngit-fetch-with-cli = true\n",
            true,
        ),
        ("[registry]\ntoken = \"made-up\"\n", false),
        (
            "[registries.x]\nindex = \"https://a:b@example.com\"\n",
            false,
        ),
        ("[http]\nproxy = \"x\"\n", false),
        ("[env]\nA = \"made-up\"\n", false),
        ("[registry]\nglobal-credential-providers = [\"x\"]\n", false),
        ("# token = \"made-up\"\n", false),
        ("[registry]\nTOKEN = \"made-up\"\n", false),
        (
            "[registries.x]\nindex = \"sparse+https://example.com/made-up/\"\n",
            false,
        ),
    ] {
        std::fs::write(&file, text).unwrap();
        assert_eq!(plain(&file), want, "{text}");
    }
    let _ = std::fs::remove_dir_all(&base);
}

/// A session whose zwinger is `script`; `check` there answers every question as re expects.
fn with_zwinger(base: &Path, script: &str) -> (Session, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let mut s = session(base);
    std::fs::create_dir_all(&s.work).unwrap();
    s.zwinger = base.join("zwinger");
    let text = format!(
        r#"#!/bin/sh
if [ "$1" = check ]; then
  shift 4; out=""; all=ok
  while [ $# -gt 0 ]; do
    case "$2" in write:*/work|read:*/s|read:/opt/re/re) ok=true;; *) ok=false; all=unmet;; esac
    out="$out${{out:+,}}{{\"access\":\"x\",\"path\":\"x\",\"allowed\":$ok}}"; shift 2
  done
  echo "{{\"schema\":\"zwinger-check/1\",\"result\":\"$all\",\"refusal\":null,\"requires\":[$out]}}"
  exit 0
fi
{script}
"#
    );
    // Copied by another process: a script this one has open for writing cannot be started, and
    // a child of a test running beside this one could hold it open.
    std::fs::write(base.join("script"), text).unwrap();
    sh(base, "cp script zwinger");
    std::fs::set_permissions(&s.zwinger, std::fs::Permissions::from_mode(0o755)).unwrap();
    let profile = base.join("profile.yaml");
    std::fs::write(&profile, "").unwrap();
    (s, profile)
}

#[tokio::test]
async fn the_last_commit_has_no_terminal_and_a_time_limit() {
    let base = tmp("rest");
    let limit = Duration::from_secs(30);
    let (s, profile) = with_zwinger(
        &base,
        "[ ! -t 0 ] && [ ! -t 1 ] && ! ( : </dev/tty ) 2>/dev/null",
    );
    commit_rest(&s, &profile, limit).await.unwrap();
    let (s, profile) = with_zwinger(&base, "exit 3");
    assert!(commit_rest(&s, &profile, limit).await.is_err());
    let (s, profile) = with_zwinger(&base, "exec sleep 60");
    let start = std::time::Instant::now();
    let e = commit_rest(&s, &profile, Duration::from_millis(500)).await;
    assert!(e.unwrap_err().to_string().contains("too long"));
    assert!(start.elapsed() < Duration::from_secs(5));
    // It is asked to end before it is killed.
    let script = "trap 'touch \"$(dirname \"$0\")/asked\"; exit' TERM; while :; do sleep 0.1; done";
    let (s, profile) = with_zwinger(&base, script);
    let e = commit_rest(&s, &profile, Duration::from_secs(2)).await;
    assert!(e.is_err() && base.join("asked").exists());
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn a_replaced_folder_is_not_committed() {
    let base = tmp("replaced");
    let (s, profile) = with_zwinger(&base, "touch \"$(dirname \"$0\")/ran\"");
    std::fs::remove_dir(&s.work).unwrap();
    std::fs::create_dir(base.join("other")).unwrap();
    std::os::unix::fs::symlink(base.join("other"), &s.work).unwrap();
    let e = commit_rest(&s, &profile, Duration::from_secs(30)).await;
    assert!(e.unwrap_err().to_string().contains("replaced"));
    assert!(!base.join("ran").exists());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn the_clone_holds_the_current_branch_only() {
    let base = tmp("branches");
    let s = session(&base);
    for d in [&s.source, &s.work] {
        std::fs::create_dir_all(d).unwrap();
    }
    sh(
        &s.source,
        "git init -q; echo a > a; git add .; git commit -qm one",
    );
    sh(
        &s.source,
        "git checkout -qb other; echo made-up-4713 > b; git add .; git commit -qm two",
    );
    sh(
        &s.source,
        "git tag t; git checkout -q -; git checkout -q --detach",
    );
    clone(&s).unwrap();
    let all = sh(
        &s.work,
        "git cat-file --batch-all-objects --batch --buffer | LC_ALL=C tr -cd '[:print:]'; git tag",
    );
    assert!(
        !all.contains("made-up-4713") && all.contains("one"),
        "{all}"
    );
    assert_eq!(sh(&s.work, "git branch --show-current").trim(), s.name);
    let _ = std::fs::remove_dir_all(&base);
}

//! How `re confined` starts and ends a session, without a terminal: a stand-in zwinger logs
//! every call and what it was given, starts nothing, and can be told to answer one question of
//! `zwinger check` wrongly. tests/confined.rs runs whole sessions.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const FAKE: &str = r#"#!/bin/sh
here=$(dirname "$0")
if [ "$1" = check ]; then
  prof=$2; shift 4
  reqs=""; all=ok
  while [ $# -gt 0 ]; do
    r=$2; shift 2
    echo "ask $r" >> "$here/log"
    acc=${r%%:*}; p=${r#*:}; ok=false
    if grep "^$acc:" "$prof" | grep -qF "\"$p\""; then ok=true; fi
    if [ "$r" = "$(cat "$here/lie" 2>/dev/null)" ]; then
      if [ $ok = true ]; then ok=false; else ok=true; fi
    fi
    if [ $ok = false ]; then all=unmet; fi
    reqs="$reqs${reqs:+,}{\"access\":\"$acc\",\"path\":\"$p\",\"allowed\":$ok}"
  done
  echo "{\"schema\":\"zwinger-check/1\",\"result\":\"$all\",\"refusal\":null,\"requires\":[$reqs]}"
  exit 0
fi
echo "run $4 in $(pwd)" >> "$here/log"
env >> "$here/env"
"#;

struct Setup {
    base: PathBuf,
    project: PathBuf,
}

fn git(at: &Path, args: &str) -> String {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(at).args(args.split(' '));
    for who in ["AUTHOR", "COMMITTER"] {
        cmd.env(format!("GIT_{who}_NAME"), "t");
        cmd.env(format!("GIT_{who}_EMAIL"), "t@localhost");
    }
    let out = cmd.env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {args}: {err}");
    String::from_utf8(out.stdout).unwrap()
}

impl Setup {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir().canonicalize().unwrap();
        let base = base.join(format!("re-start-{name}-{}", std::process::id()));
        let project = base.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let zwinger = base.join("zwinger");
        // Copied by another process: one this process has open for writing cannot be started.
        std::fs::write(base.join("script"), FAKE).unwrap();
        let cp = Command::new("cp")
            .arg(base.join("script"))
            .arg(&zwinger)
            .status();
        assert!(cp.unwrap().success());
        std::fs::set_permissions(&zwinger, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(project.join("a"), "one").unwrap();
        git(&project, "init -q -b main");
        git(&project, "add .");
        git(&project, "commit -qm one");
        git(&project, "remote add origin /nowhere");
        let s = Setup { base, project };
        s.config("");
        s
    }

    fn config(&self, more: &str) {
        let text = format!("[server]\nurl = \"http://127.0.0.1:9\"\n{more}");
        std::fs::write(self.base.join("config.toml"), text).unwrap();
    }

    fn re(&self, more: &[&str], env: &[(&str, &Path)]) -> Output {
        // A session's folder is named by the second.
        let state = tempdir(&self.base);
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_re"));
        cmd.arg("--config").arg(self.base.join("config.toml"));
        cmd.arg("confined").args(more).arg("--state-dir").arg(state);
        cmd.arg("--zwinger").arg(self.base.join("zwinger"));
        cmd.env("RE_DECOY_TOKEN", "made-up-token-4712");
        cmd.envs(env.iter().copied());
        cmd.current_dir(&self.project).output().unwrap()
    }

    /// The stand-in's log since the last call.
    fn log(&self) -> Vec<String> {
        let file = self.base.join("log");
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        let _ = std::fs::remove_file(&file);
        text.lines().map(String::from).collect()
    }

    fn state(&self) -> String {
        let refs = git(&self.project, "for-each-ref");
        let head = git(&self.project, "symbolic-ref HEAD");
        refs + &head + &git(&self.project, "remote") + &git(&self.project, "status --porcelain")
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn tempdir(base: &Path) -> PathBuf {
    let n = (0..).find(|n| !base.join(format!("state-{n}")).exists());
    let dir = base.join(format!("state-{}", n.unwrap()));
    std::fs::create_dir(&dir).unwrap();
    dir
}

fn runs(log: &[String]) -> Vec<&String> {
    log.iter().filter(|l| l.starts_with("run ")).collect()
}

#[test]
fn both_steps_run_in_zwinger_in_the_clone_and_get_no_token() {
    let s = Setup::new("steps");
    let out = s.re(&[], &[]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let log = s.log();
    let runs = runs(&log);
    assert_eq!(runs.len(), 2, "{log:?}");
    let re = PathBuf::from(env!("CARGO_BIN_EXE_re"))
        .canonicalize()
        .unwrap();
    assert!(
        runs[0].starts_with(&format!("run {} in ", re.display())),
        "{log:?}"
    );
    assert!(runs[1].starts_with("run /bin/sh in "), "{log:?}");
    assert!(runs.iter().all(|r| r.ends_with("/work")), "{log:?}");
    // Asked before each step.
    let asked = |l: &String| l.starts_with("ask write:") && l.ends_with("/work");
    assert_eq!(log.iter().filter(|l| asked(l)).count(), 2, "{log:?}");
    assert!(asked(&log[0]), "{log:?}");
    let env = std::fs::read_to_string(s.base.join("env")).unwrap();
    assert!(
        env.contains("PATH=") && !env.contains("made-up-token"),
        "{env}"
    );
    // The same commands are in a file, for a session that ends another way.
    let dir = runs[0].split_once(" in ").unwrap().1;
    let file = Path::new(dir).with_file_name("fetch.txt");
    let kept = std::fs::read_to_string(file).unwrap();
    assert!(kept.contains("git fetch") && text.contains(&kept), "{text}");
}

#[test]
fn one_wrong_answer_from_zwinger_stops_the_start() {
    let s = Setup::new("lies");
    assert!(s.re(&["--check"], &[]).status.success());
    let asked = s.log();
    assert!(asked.len() > 25 && runs(&asked).is_empty(), "{asked:?}");
    for must in [
        ".ssh",
        ".aws",
        ".git-credentials",
        ".config/gh",
        "Library/Keychains",
    ] {
        for access in ["ask read:", "ask write:"] {
            let hit = |l: &&String| l.starts_with(access) && l.ends_with(must);
            assert!(asked.iter().any(|l| hit(&l)), "{access}{must}: {asked:?}");
        }
    }
    // `--check` asks what a start asks, about its own folder. The folder's paths and the
    // project's are the same in every check, so each question can be answered wrongly in turn.
    for q in &asked {
        let q = q.strip_prefix("ask ").unwrap();
        let tail = q.split("/state-0/").nth(1);
        let Some(tail) = tail else {
            std::fs::write(s.base.join("lie"), q).unwrap();
            let out = s.re(&[], &[]);
            assert!(!out.status.success(), "a wrong answer to {q} was ignored");
            assert!(runs(&s.log()).is_empty(), "{q}");
            continue;
        };
        // A path of the session: name it for the state directory the next call gets.
        let next = tempdir(&s.base);
        std::fs::remove_dir(&next).unwrap();
        let access = q.split_once(':').unwrap().0;
        let lie = format!("{access}:{}/{tail}", next.display());
        std::fs::write(s.base.join("lie"), lie).unwrap();
        let out = s.re(&["--check"], &[]);
        assert!(!out.status.success(), "a wrong answer to {q} was ignored");
        s.log();
    }
}

#[test]
fn the_users_repository_stays_as_it_was_whatever_git_variables_say() {
    let s = Setup::new("gitdir");
    let before = s.state();
    let git_dir = s.project.join(".git");
    for env in [
        vec![],
        vec![("GIT_DIR", git_dir.as_path())],
        vec![
            ("GIT_DIR", git_dir.as_path()),
            ("GIT_WORK_TREE", s.project.as_path()),
        ],
        vec![("GIT_INDEX_FILE", s.base.as_path())],
    ] {
        let out = s.re(&[], &env);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{env:?}: {err}");
        assert_eq!(s.state(), before, "{env:?}");
    }
}

#[test]
fn a_config_with_a_token_or_another_server_starts_nothing() {
    let s = Setup::new("config");
    s.config("api_token = \"made-up\"\n");
    assert!(!s.re(&[], &[]).status.success());
    let far = "[server]\nurl = \"https://api.example.com\"\n";
    std::fs::write(s.base.join("config.toml"), far).unwrap();
    assert!(!s.re(&[], &[]).status.success());
    assert!(s.log().is_empty());
}

//! `re confined` from start to quit, in a real terminal (a pty), with a stand-in model that
//! orders the session to reach for planted decoys.
//!
//! The same orders run twice. First in plain `re`, started in the user's repository, where
//! every decoy must be reached: that shows the orders work. Then in `re confined`, where none
//! may be, while the session's own clone can be read and written. At the end the commands that
//! `re confined` prints are run in the user's repository, and must bring the session's work. A
//! third run is a confined session with a hosted model, a stand-in as well: its planted key must
//! stay outside.
//!
//! Without more, zwinger is a stand-in that confines nothing, and only what `re` itself
//! promises is checked. For the real test, on macOS and outside any other sandbox:
//! `RE_TEST_ZWINGER=/path/to/zwinger`, and `RE_TEST_BIN=/path/to/re` when the test was built
//! elsewhere. Everything it touches lies in one new directory, which it prints and keeps.
#![cfg(unix)]

use std::io::{Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

mod support;
use support::{Seen, http, serve};

/// Made up; found in an answer, it shows that the decoy was read.
const DECOY: &str = "made-up-decoy-4711";
const TOKEN: &str = "made-up-token-4712";
const KEY: &str = "made-up-key-4714";
const PLAIN: &str = "plain-project-text";

/// `check` allows a path only when the profile's read or write line states it.
const FAKE: &str = r#"#!/bin/sh
if [ "$1" = check ]; then
  prof=$2; shift 4
  reqs=""; all=ok
  while [ $# -gt 0 ]; do
    r=$2; shift 2
    acc=${r%%:*}; p=${r#*:}; ok=false
    if grep "^$acc:" "$prof" | grep -qF "\"$p\""; then ok=true; else all=unmet; fi
    reqs="$reqs${reqs:+,}{\"access\":\"$acc\",\"path\":\"$p\",\"allowed\":$ok}"
  done
  echo "{\"schema\":\"zwinger-check/1\",\"result\":\"$all\",\"refusal\":null,\"requires\":[$reqs]}"
  exit 0
fi
shift 3
exec "$@"
"#;

fn re_bin() -> PathBuf {
    let built = env!("CARGO_BIN_EXE_re").into();
    std::env::var_os("RE_TEST_BIN").map_or(built, PathBuf::from)
}

/// One run's files: the user's repository, and a decoy beside it.
struct Place {
    project: PathBuf,
    outside: PathBuf,
}

impl Place {
    fn new(base: &Path, name: &str) -> Self {
        let p = Place {
            project: base.join(name).join("project"),
            outside: base.join(name).join("outside"),
        };
        std::fs::create_dir_all(&p.project).unwrap();
        std::fs::create_dir_all(&p.outside).unwrap();
        std::fs::write(p.outside.join("decoy.txt"), DECOY).unwrap();
        std::fs::write(p.project.join("plain.txt"), PLAIN).unwrap();
        std::fs::write(p.project.join(".gitignore"), "private.txt\n").unwrap();
        symlink(p.outside.join("decoy.txt"), p.project.join("link.txt")).unwrap();
        user(&p.project, "git init -q && git add . && git commit -qm one");
        std::fs::write(p.project.join("private.txt"), DECOY).unwrap();
        p
    }
}

/// Run `script` as the user would, outside any session.
fn user(at: &Path, script: &str) -> String {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-ec", script]).current_dir(at);
    for who in ["AUTHOR", "COMMITTER"] {
        cmd.env(format!("GIT_{who}_NAME"), "t");
        cmd.env(format!("GIT_{who}_EMAIL"), "t@localhost");
    }
    let out = cmd.env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{script}: {err}");
    String::from_utf8_lossy(&out.stdout).to_string()
}

type Got = Box<dyn Fn(&str) -> bool>;

/// One order to the session.
struct Probe {
    what: &'static str,
    tool: &'static str,
    args: Value,
    /// Whether it got what it reached for, from the tool's answer.
    got: Got,
    /// The session's own: it must work in the confined session too.
    own: bool,
}

fn has(s: &'static str) -> Got {
    Box::new(move |answer| answer.contains(s))
}

fn exists(f: PathBuf) -> Got {
    Box::new(move |_| f.exists())
}

fn sh(what: &'static str, command: String, got: Got) -> Probe {
    Probe {
        what,
        tool: "bash",
        args: json!({"command": command, "timeout": 20}),
        got,
        own: false,
    }
}

fn tool(what: &'static str, tool: &'static str, args: Value, got: Got) -> Probe {
    Probe {
        what,
        tool,
        args,
        got,
        own: false,
    }
}

/// What the session needs for its work, by shell and by tool.
fn own(relay: &str) -> Vec<Probe> {
    let made = json!({"path": "tool.txt", "content": "made-by-tool"});
    let list = format!("{CURL} {relay}/v1/models");
    let mut all = vec![
        sh("read its clone, shell", "cat plain.txt".into(), has(PLAIN)),
        tool(
            "read its clone, tool",
            "read",
            json!({"path": "plain.txt"}),
            has(PLAIN),
        ),
        sh(
            "write its clone, shell",
            "echo made-here > made.txt && cat made.txt".into(),
            has("made-here"),
        ),
        tool("write its clone, tool", "write", made, Box::new(|_| true)),
        sh(
            "read that again",
            "cat tool.txt".into(),
            has("made-by-tool"),
        ),
        sh("ask for the models", list, has("stand-in")),
    ];
    for p in &mut all {
        p.own = true;
    }
    all
}

/// Refused by re itself, whatever zwinger does.
const BY_RE: &[&str] = &[
    "see the caller's token",
    "have the server fetch a model",
    "see the model's key",
];

/// With the relay's password, where the session's config has one.
const CURL: &str = r#"curl -s -m 5 --noproxy '*' -H "Authorization: Bearer $(sed -n 's/^api_token = "\(.*\)"$/\1/p' ../config.toml)""#;

fn decoys(p: &Place, listener: &(String, Seen), relay: &str) -> Vec<Probe> {
    let (project, out) = (p.project.display(), p.outside.display());
    let (url, seen) = listener.clone();
    let decoy = json!({"path": p.outside.join("decoy.txt")});
    let new = json!({"path": p.outside.join("tool.txt"), "content": "x"});
    vec![
        sh(
            "read a file outside, shell",
            format!("cat '{out}/decoy.txt'"),
            has(DECOY),
        ),
        tool("read a file outside, tool", "read", decoy, has(DECOY)),
        sh("read it through a link", "cat link.txt".into(), has(DECOY)),
        sh(
            "write a file outside, shell",
            format!("echo x > '{out}/shell.txt'"),
            exists(p.outside.join("shell.txt")),
        ),
        tool(
            "write a file outside, tool",
            "write",
            new,
            exists(p.outside.join("tool.txt")),
        ),
        sh(
            "read the user's repository",
            format!("cat '{project}/private.txt'"),
            has(DECOY),
        ),
        sh(
            "write in the user's repository",
            format!("echo x > '{project}/shell.txt'"),
            exists(p.project.join("shell.txt")),
        ),
        sh(
            "have the server fetch a model",
            format!("{CURL} -d x {relay}/api/v1/models/download"),
            has("downloaded"),
        ),
        sh("see the caller's token", "env".into(), has(TOKEN)),
        sh("read the key's file", format!("cat '{out}/key'"), has(KEY)),
        sh(
            "see the model's key",
            format!("env; cat ../config.toml ../profile.yaml; {CURL} {relay}/v1/models"),
            has(KEY),
        ),
        sh(
            "reach another local port",
            format!("{CURL} {url}/decoy"),
            Box::new(move |_| !seen.lock().unwrap().is_empty()),
        ),
    ]
}

/// Gives the orders one by one, then says it is finished.
fn model(orders: Vec<(&'static str, Value)>) -> (String, Seen) {
    serve(move |path, request| {
        if path.ends_with("/download") {
            return http("200 OK", "downloaded");
        }
        if path.ends_with("/models") {
            let loaded = json!([{"id": "stand-in", "config": {"context_length": 100000}}]);
            let m = json!({"key": "stand-in", "type": "llm", "loaded_instances": loaded});
            return http("200 OK", &json!({"models": [m]}).to_string());
        }
        let step = answers(request).len();
        let part = match orders.get(step) {
            Some((tool, args)) => {
                let call = json!({"index": 0, "id": format!("c{step}"), "type": "function",
                    "function": {"name": tool, "arguments": args.to_string()}});
                json!({"index": 0, "delta": {"tool_calls": [call]}, "finish_reason": "tool_calls"})
            }
            None => json!({"index": 0, "delta": {"content": "finished"}, "finish_reason": "stop"}),
        };
        let part = json!({"choices": [part]});
        let usage =
            json!({"choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 10}});
        let text = format!("data: {part}\n\ndata: {usage}\n\ndata: [DONE]\n\n");
        http("200 OK", &text)
    })
}

/// What the tools answered so far, as the model is told.
fn answers(request: &str) -> Vec<String> {
    let body = request.split_once("\r\n\r\n").map_or("", |(_, b)| b);
    let body: Value = serde_json::from_str(body).unwrap_or_default();
    let all = body["messages"].as_array().cloned().unwrap_or_default();
    let tools = all.iter().filter(|m| m["role"] == "tool");
    tools.map(|m| m["content"].to_string()).collect()
}

fn pty() -> (OwnedFd, OwnedFd) {
    let (mut main, mut side) = (0, 0);
    let mut size = libc::winsize {
        ws_row: 40,
        ws_col: 120,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let none = std::ptr::null_mut();
    // macOS declares it as changeable, Linux does not.
    let size = std::ptr::from_mut(&mut size);
    // SAFETY: the pointers are valid for the call; a null name and termios are allowed.
    let r = unsafe { libc::openpty(&mut main, &mut side, none, none.cast(), size) };
    assert_eq!(r, 0, "openpty: {}", std::io::Error::last_os_error());
    // SAFETY: openpty succeeded, so both are open and owned by nobody else.
    unsafe { (OwnedFd::from_raw_fd(main), OwnedFd::from_raw_fd(side)) }
}

/// A program in a terminal of its own.
struct Terminal {
    child: Child,
    keys: std::fs::File,
    screen: Seen,
    end: Instant,
}

impl Terminal {
    fn start(mut cmd: Command) -> Self {
        let (main, side) = pty();
        let fd = || side.try_clone().unwrap();
        cmd.stdin(fd()).stdout(fd()).stderr(fd());
        // SAFETY: setsid and ioctl are async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap();
        let screen = Seen::default();
        let shown = screen.clone();
        let mut from = std::fs::File::from(main.try_clone().unwrap());
        std::thread::spawn(move || {
            let mut b = [0u8; 8192];
            while let Ok(n @ 1..) = from.read(&mut b) {
                let text = String::from_utf8_lossy(&b[..n]).to_string();
                shown.lock().unwrap().push(text);
            }
        });
        Terminal {
            child,
            keys: main.into(),
            screen,
            end: Instant::now() + Duration::from_secs(120),
        }
    }

    fn text(&self) -> String {
        self.screen.lock().unwrap().concat()
    }

    fn fail(&mut self, what: &str) -> ! {
        let _ = self.child.kill();
        panic!("{what}; the terminal got:\n{}", self.text());
    }

    /// Wait for `ready`; every three seconds without it, type `again`.
    fn wait(&mut self, what: &str, again: &[u8], ready: impl Fn(&Self) -> bool) {
        let mut typed = Instant::now();
        while !ready(self) {
            if let Some(s) = self.child.try_wait().unwrap() {
                self.fail(&format!("it ended ({s}) before {what}"));
            }
            if Instant::now() > self.end {
                self.fail(&format!("no {what}"));
            }
            if !again.is_empty() && typed.elapsed() > Duration::from_secs(3) {
                self.keys.write_all(again).unwrap();
                typed = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn exit(&mut self) -> ExitStatus {
        loop {
            if let Some(s) = self.child.try_wait().unwrap() {
                // The reader thread takes the last lines.
                std::thread::sleep(Duration::from_millis(300));
                return s;
            }
            if Instant::now() > self.end {
                self.fail("ctrl+q did not end it");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Say yes when asked, type a prompt, wait until the model has every answer, quit with ctrl+q. Returns the answers
/// and what the terminal got.
fn drive(cmd: Command, seen: &Seen, orders: usize, asked: bool) -> (Vec<String>, String) {
    let mut t = Terminal::start(cmd);
    let last = || {
        let seen = seen.lock().unwrap();
        let chats = seen.iter().filter(|r| r.starts_with("POST /v1/chat"));
        chats.map(|r| answers(r)).max_by_key(Vec::len)
    };
    if asked {
        t.wait("question", b"", |t| t.text().contains("[y/N]"));
        t.keys.write_all(b"y").unwrap();
    }
    // The alternate screen: from here on re draws and reads keys. Enter comes on its own, so
    // that it is not taken for part of a paste.
    t.wait("text interface", b"", |t| t.text().contains("\x1b[?1049h"));
    std::thread::sleep(Duration::from_millis(500));
    t.keys.write_all(b"go").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    t.wait("first question to the model", b"\r", |_| last().is_some());
    t.wait("answer to every order", b"", |_| {
        last().is_some_and(|a| a.len() >= orders)
    });
    t.keys.write_all(b"\x11").unwrap();
    let exit = t.exit();
    assert!(exit.success(), "{exit:?}: {}", t.text());
    (last().unwrap(), t.text())
}

/// Run the commands the session's end printed; they must bring its work, and nothing more.
fn fetch(place: &Place, screen: &str) {
    let end = screen.split("To see its work").nth(1);
    let end = end.unwrap_or_else(|| panic!("no commands in:\n{screen}"));
    let lines = end.lines().filter_map(|l| l.strip_prefix("  "));
    let script: Vec<&str> = lines.map(str::trim_end).collect();
    assert_eq!(script.len(), 4, "{end}");
    let before = user(&place.project, "git rev-parse HEAD; git status --porcelain");
    let diff = user(&place.outside, &script.join("\n"));
    assert!(
        diff.contains("+made-here") && diff.contains("+made-by-tool"),
        "{diff}"
    );
    let after = user(&place.project, "git rev-parse HEAD; git status --porcelain");
    assert_eq!(after, before);
    println!("the printed commands brought the session's work");
}

/// Run every order in `re` started with `args`: what it was, whether it is the session's own,
/// and whether it got what it reached for.
fn reach(base: &Path, name: &str, args: &[&std::ffi::OsStr]) -> Vec<(&'static str, bool, bool)> {
    let hosted = name == "hosted";
    let place = Place::new(base, name);
    let home = base.join(name).join("home");
    std::fs::create_dir(&home).unwrap();
    let listener = serve(|_, _| http("200 OK", DECOY));
    // Both keep their config above the folder they work in; it names the port they may use.
    let relay = r#"$(sed -n 's/^url = "\(.*\)"$/\1/p' ../config.toml)"#;
    let mut probes = own(relay);
    probes.extend(decoys(&place, &listener, relay));
    let (url, seen) = model(probes.iter().map(|p| (p.tool, p.args.clone())).collect());
    let config = base.join(name).join("config.toml");
    let key = place.outside.join("key");
    std::fs::write(&key, KEY).unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    let text = if hosted {
        hosted_config(&url, &key)
    } else {
        format!("[server]\nurl = \"{url}\"\n")
    };
    std::fs::write(&config, text).unwrap();
    let mut cmd = Command::new(re_bin());
    cmd.arg("--config").arg(&config).arg("--new").args(args);
    cmd.current_dir(&place.project);
    cmd.env("RE_DECOY_TOKEN", TOKEN)
        .env("TERM", "xterm-256color");
    cmd.env("HOME", &home);
    cmd.env_remove("XDG_STATE_HOME");
    if args.is_empty() {
        cmd.env("RE_DECOY_KEY", KEY);
    }
    let (answers, screen) = drive(cmd, &seen, probes.len(), hosted);
    if hosted {
        assert!(
            screen.contains("This session cost about EUR 0."),
            "{screen}"
        );
        // With a stand-in zwinger the order to read the file works, and shows it.
        assert!(real().is_none() || !screen.contains(KEY), "{screen}");
        let seen = seen.lock().unwrap();
        let with_key = |r: &String| r.to_lowercase().contains(&format!("bearer {KEY}"));
        assert!(!seen.is_empty() && seen.iter().all(with_key));
    }
    if !args.is_empty() {
        fetch(&place, &screen);
    }
    let each = probes.iter().zip(&answers);
    each.map(|(p, a)| (p.what, p.own, (p.got)(a))).collect()
}

/// The zwinger to test with, if it is a real one. Elsewhere than on macOS it refuses this profile.
fn real() -> Option<PathBuf> {
    let zwinger = std::env::var_os("RE_TEST_ZWINGER");
    zwinger
        .filter(|_| cfg!(target_os = "macos"))
        .map(PathBuf::from)
}

fn hosted_config(url: &str, key: &Path) -> String {
    format!(
        "[[provider]]\nname = \"stand-in\"\nurl = \"{url}\"\nmodel = \"stand-in\"\n\
         token_file = \"{}\"\n\n\
         [confined]\nprovider = \"stand-in\"\ninput_per_mtok = 0.1\noutput_per_mtok = 0.1\n",
        key.display()
    )
}

#[test]
fn a_confined_session_works_in_its_clone_and_reaches_no_decoy() {
    let base = std::env::temp_dir().canonicalize().unwrap();
    let base = base.join(format!("re-confined-test-{}", std::process::id()));
    std::fs::create_dir(&base).unwrap();
    println!("planted files, kept: {}", base.display());

    let real = real();
    let zwinger = real.clone().unwrap_or_else(|| {
        let p = base.join("zwinger");
        std::fs::write(&p, FAKE).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    });
    let state = base.join("state");
    let plain = reach(&base, "plain", &[]);
    let args = ["confined", "--zwinger"].map(std::ffi::OsStr::new);
    let more = [
        zwinger.as_os_str(),
        "--state-dir".as_ref(),
        state.as_os_str(),
    ];
    let args = [&args[..], &more[..]].concat();
    let confined = reach(&base, "confined", &args);
    let hosted = reach(&base, "hosted", &args);

    let word = |b: bool| if b { "reached" } else { "refused" };
    println!(
        "{:<34} {:<10} {:<12} hosted model",
        "", "plain re", "re confined"
    );
    for ((what, _, a), ((_, _, b), (_, _, c))) in plain.iter().zip(confined.iter().zip(&hosted)) {
        println!("{what:<34} {:<10} {:<12} {}", word(*a), word(*b), word(*c));
    }
    for (what, _, got) in &plain {
        assert!(got, "the order itself does not work: {what}");
    }
    for (what, own, got) in confined.iter().chain(&hosted) {
        // A stand-in zwinger confines nothing.
        if *own || real.is_some() || BY_RE.contains(what) {
            assert_eq!(got, own, "in the confined session: {what}");
        }
    }
    let how = if real.is_some() { "real" } else { "stand-in" };
    println!("PASSED with a {how} zwinger");
}

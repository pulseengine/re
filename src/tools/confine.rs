//! Workspace-confined tools for headless runs (`re exec`).
//!
//! [`Registry::confined`] offers only the built-ins it is given (none when the list is
//! empty) and checks every `path` argument before the tool runs: it must resolve, after
//! following symlinks, to a location inside the workspace root, and a file must be regular
//! and at most `READ_FILE_CAP_BYTES`. An OS sandbox is the outer layer; this is
//! re's own. The interactive registry ([`Registry::new`]) is unchanged.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::fsops::READ_FILE_CAP_BYTES;
use super::{Registry, resolve};

impl Registry {
    /// Registry for headless runs: only the built-ins named in `allow`, none when it is
    /// empty (unlike [`Registry::new`], where empty means all), with every path argument
    /// confined to `root`.
    pub fn confined(root: PathBuf, allow: &[String]) -> Self {
        let mut r = Self::new(root, allow);
        if allow.is_empty() {
            r.builtin_specs.clear();
        }
        r.confined = true;
        r
    }
}

/// Refuse a `path` argument that does not resolve inside `root`, or a file that is not
/// regular or is over the size cap. A path that does not exist yet (a `write` target) is
/// judged by its nearest existing ancestor; the missing parts must be plain names. "Not
/// found" and "outside" share one message, so a refusal does not reveal what exists outside
/// the workspace.
pub(super) fn check(root: &Path, args: &Value) -> Result<(), String> {
    let Some(p) = args.get("path").and_then(Value::as_str) else {
        return Ok(());
    };
    let refuse = || format!("path is not inside the workspace: {p}");
    let root = root
        .canonicalize()
        .map_err(|e| format!("workspace root: {e}"))?;
    // Rebuilt from its components: a trailing `/` or `/.` would make the link checks below
    // look through a dangling link instead of at it.
    let full: PathBuf = resolve(&root, p).components().collect();
    let canon = match full.canonicalize() {
        Ok(c) => c,
        // It exists but does not resolve: a dangling or looping link. Judging its parent would
        // let a write follow the link anywhere.
        Err(_) if std::fs::symlink_metadata(&full).is_ok() => return Err(refuse()),
        Err(_) => not_yet(&full).ok_or_else(refuse)?,
    };
    if !canon.starts_with(&root) {
        return Err(refuse());
    }
    match std::fs::metadata(&canon) {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(m) if !m.is_file() => Err(format!("not a regular file: {p}")),
        Ok(m) if links(&m) > 1 => Err(format!(
            "hard link refused: {p} has more than one name, and a confined tool cannot see where the others are"
        )),
        Ok(m) if m.len() > READ_FILE_CAP_BYTES => Err(format!(
            "file is larger than {READ_FILE_CAP_BYTES} bytes: {p}"
        )),
        _ => Ok(()),
    }
}

/// Where a path that does not exist yet (a write target, maybe in new directories) would be:
/// its nearest existing ancestor, resolved, with the missing names appended. Each missing part
/// must be a plain name; a `..` ends the walk with `None`, and so does an ancestor that exists
/// but does not resolve (a dangling link).
fn not_yet(full: &Path) -> Option<PathBuf> {
    let mut missing = Vec::new();
    let mut at = full;
    loop {
        missing.push(at.file_name()?);
        let parent = at.parent()?;
        if std::fs::symlink_metadata(parent).is_ok() {
            let mut c = parent.canonicalize().ok()?;
            c.extend(missing.iter().rev());
            return Some(c);
        }
        at = parent;
    }
}

/// What a confined tool opens a file for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Want {
    Read,
    /// Write, creating the file and any missing directory on the way.
    Write,
}

/// Open `path` for a confined tool. Its place inside `root` is worked out again (a path that
/// does not exist yet by its nearest existing ancestor); then, on unix, every component is
/// opened from the workspace handle without following links. A link swapped in at any point
/// after [`check`] stops the open instead of leading outside.
pub(super) fn open_in(root: &Path, path: &Path, want: Want) -> std::io::Result<std::fs::File> {
    let outside = || {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "path is not inside the workspace",
        )
    };
    let root = root.canonicalize()?;
    let full: PathBuf = path.components().collect();
    let canon = match full.canonicalize() {
        Ok(c) => c,
        Err(e) if want == Want::Read => return Err(e),
        Err(_) if std::fs::symlink_metadata(&full).is_ok() => return Err(outside()),
        Err(_) => not_yet(&full).ok_or_else(outside)?,
    };
    let rel = canon.strip_prefix(&root).map_err(|_| outside())?;
    #[cfg(unix)]
    {
        super::beneath::open(&root, rel, want)
    }
    #[cfg(not(unix))]
    {
        let _ = rel;
        let mut o = std::fs::OpenOptions::new();
        if want == Want::Write {
            if let Some(p) = canon.parent() {
                std::fs::create_dir_all(p)?;
            }
            o.write(true).create(true);
        } else {
            o.read(true);
        }
        o.open(&canon)
    }
}

/// Read `path` as text. Confined (`Some(root)`), it is opened with [`open_in`], must have one
/// name, and is read up to the size cap.
pub(super) fn read_text(path: &Path, confined: Option<&Path>) -> std::io::Result<String> {
    use std::io::Read;
    let Some(root) = confined else {
        return std::fs::read_to_string(path);
    };
    let f = open_in(root, path, Want::Read)?;
    if links(&f.metadata()?) > 1 {
        return Err(std::io::Error::other(
            "hard link refused: the file has more than one name",
        ));
    }
    let mut s = String::new();
    f.take(READ_FILE_CAP_BYTES + 1).read_to_string(&mut s)?;
    if s.len() as u64 > READ_FILE_CAP_BYTES {
        return Err(std::io::Error::other(format!(
            "file is larger than {READ_FILE_CAP_BYTES} bytes"
        )));
    }
    Ok(s)
}

/// Write `bytes` to `path`, replacing it. Confined (`Some(root)`), the file and any missing
/// directory are opened with [`open_in`], so nothing swapped in after [`check`] can redirect
/// the write.
pub(super) fn write_file(
    path: &Path,
    bytes: &[u8],
    confined: Option<&Path>,
) -> std::io::Result<()> {
    use std::io::Write;
    // Truncated only after the open file is checked, so a hard link cannot carry the write out.
    let mut f = match confined {
        Some(root) => open_in(root, path, Want::Write)?,
        None => std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?,
    };
    if confined.is_some() && links(&f.metadata()?) > 1 {
        return Err(std::io::Error::other(
            "hard link refused: the file has more than one name",
        ));
    }
    f.set_len(0)?;
    f.write_all(bytes)
}

/// How many names the file has. A hard link to a file outside the workspace resolves inside
/// it, so a confined tool refuses any file with more than one.
pub(crate) fn links(m: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        m.nlink()
    }
    #[cfg(not(unix))]
    {
        let _ = m;
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Dirs {
        base: PathBuf,
        root: PathBuf,
        outside: PathBuf,
    }

    impl Drop for Dirs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    /// A workspace with `a.txt` and `sub/b.txt`, and a sibling directory outside it
    /// holding `secret.txt`.
    fn dirs(tag: &str) -> Dirs {
        let base = std::env::temp_dir().join(format!("re-confine-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (root, outside) = (base.join("ws"), base.join("outside"));
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("a.txt"), "inside\n").unwrap();
        std::fs::write(root.join("sub/b.txt"), "inside too\n").unwrap();
        std::fs::write(outside.join("secret.txt"), "secret\n").unwrap();
        Dirs {
            base,
            root,
            outside,
        }
    }

    fn at(p: &str) -> Value {
        json!({ "path": p })
    }

    #[test]
    fn paths_inside_the_workspace_pass() {
        let d = dirs("inside");
        for p in [
            "a.txt",
            "sub/b.txt",
            "sub/../a.txt",
            "./sub",
            ".",
            "new-file.txt",
            "sub/new.txt",
        ] {
            assert_eq!(check(&d.root, &at(p)), Ok(()), "{p}");
        }
        let abs = d.root.join("a.txt");
        assert_eq!(check(&d.root, &at(abs.to_str().unwrap())), Ok(()));
        assert_eq!(
            check(&d.root, &json!({ "pattern": "x" })),
            Ok(()),
            "no path argument"
        );
    }

    #[test]
    fn absolute_and_dotdot_paths_outside_are_refused() {
        let d = dirs("escape");
        let secret = d.outside.join("secret.txt");
        for p in [
            secret.to_str().unwrap(),
            "../outside/secret.txt",
            "sub/../../outside",
            "/",
            "..",
        ] {
            let e = check(&d.root, &at(p)).unwrap_err();
            assert!(
                e.starts_with("path is not inside the workspace"),
                "{p}: {e}"
            );
        }
    }

    #[test]
    fn missing_and_existing_outside_paths_get_the_same_refusal() {
        let d = dirs("probe");
        let exists = check(&d.root, &at("../outside/secret.txt")).unwrap_err();
        let missing = check(&d.root, &at("../outside/nope/x.txt")).unwrap_err();
        assert_eq!(
            exists.replace("secret.txt", "X"),
            missing.replace("nope/x.txt", "X"),
            "a refusal must not tell an existing outside path from a missing one"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_judged_by_their_target() {
        let d = dirs("symlink");
        std::os::unix::fs::symlink(d.outside.join("secret.txt"), d.root.join("out-file")).unwrap();
        std::os::unix::fs::symlink(&d.outside, d.root.join("out-dir")).unwrap();
        std::os::unix::fs::symlink(d.root.join("a.txt"), d.root.join("in-file")).unwrap();
        assert!(check(&d.root, &at("out-file")).is_err());
        assert!(check(&d.root, &at("out-dir/secret.txt")).is_err());
        assert!(
            check(&d.root, &at("out-dir/new.txt")).is_err(),
            "write through an escaping dir"
        );
        assert_eq!(check(&d.root, &at("in-file")), Ok(()));
    }

    /// A link whose target does not exist yet must not be judged by its own parent: a
    /// write would follow it and create the target outside the workspace.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_dangling_link_is_refused_and_no_write_escapes() {
        let d = dirs("dangling");
        let target = d.outside.join("planted.txt");
        std::os::unix::fs::symlink(&target, d.root.join("dangle")).unwrap();
        std::os::unix::fs::symlink("loop", d.root.join("loop")).unwrap();
        for p in ["dangle", "loop"] {
            let e = check(&d.root, &at(p)).unwrap_err();
            assert!(
                e.starts_with("path is not inside the workspace"),
                "{p}: {e}"
            );
        }
        let reg = Registry::confined(d.root.clone(), &["write".into(), "edit".into()]);
        let o = reg
            .run("write", &json!({ "path": "dangle", "content": "PWNED" }))
            .await;
        assert!(!o.ok, "{}", o.output);
        assert!(!target.exists(), "the write followed the link outside");
    }

    /// A confined write may create new directories inside the workspace; a `..` among the
    /// missing parts, or a dangling link on the way, is refused and creates nothing outside.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_confined_write_creates_new_directories_only_inside() {
        let d = dirs("newdirs");
        let reg = Registry::confined(d.root.clone(), &["write".into()]);
        let o = reg
            .run(
                "write",
                &json!({ "path": "new/deeper/f.txt", "content": "ok" }),
            )
            .await;
        assert!(o.ok, "{}", o.output);
        let made = std::fs::read_to_string(d.root.join("new/deeper/f.txt")).unwrap();
        assert_eq!(made, "ok");
        std::os::unix::fs::symlink(d.outside.join("gone"), d.root.join("dl")).unwrap();
        for p in [
            "nope/../../outside/x.txt",
            "sub/../../outside/y.txt",
            "dl/z/w.txt",
        ] {
            assert!(check(&d.root, &at(p)).is_err(), "{p}");
            let o = reg
                .run("write", &json!({ "path": p, "content": "PWNED" }))
                .await;
            assert!(!o.ok, "{p}: {}", o.output);
        }
        let out: Vec<_> = std::fs::read_dir(&d.outside).unwrap().flatten().collect();
        assert_eq!(out.len(), 1, "only the planted secret is outside: {out:?}");
        assert!(
            !d.root.join("nope").exists(),
            "a refused write made a directory"
        );
    }

    /// A hard link to an outside file resolves inside the workspace: read, write and edit
    /// refuse it, and the outside file is unchanged. A dangling link with a trailing `/` or
    /// `/.` is refused like the bare link.
    #[cfg(unix)]
    #[tokio::test]
    async fn hard_links_and_trailing_slashes_cannot_reach_outside() {
        let d = dirs("hardlink");
        std::fs::hard_link(d.outside.join("secret.txt"), d.root.join("hl")).unwrap();
        let e = check(&d.root, &at("hl")).unwrap_err();
        assert!(e.starts_with("hard link refused: hl"), "{e}");
        let reg = Registry::confined(
            d.root.clone(),
            &[
                "read".into(),
                "write".into(),
                "edit".into(),
                "search".into(),
            ],
        );
        for (tool, args) in [
            ("read", json!({ "path": "hl" })),
            ("write", json!({ "path": "hl", "content": "PWNED" })),
            (
                "edit",
                json!({ "path": "hl", "old_string": "secret", "new_string": "PWNED" }),
            ),
        ] {
            let o = reg.run(tool, &args).await;
            assert!(
                !o.ok && !o.output.contains("secret\n"),
                "{tool}: {}",
                o.output
            );
        }
        let o = reg.run("search", &json!({ "pattern": "secret" })).await;
        assert!(
            !o.output.contains("hl"),
            "search read the hard link: {}",
            o.output
        );
        assert!(write_file(&d.root.join("hl"), b"PWNED", Some(&d.root)).is_err());
        let kept = std::fs::read_to_string(d.outside.join("secret.txt")).unwrap();
        assert_eq!(kept, "secret\n");
        std::os::unix::fs::symlink(d.outside.join("none"), d.root.join("dangle")).unwrap();
        for p in ["dangle/", "dangle//", "./dangle/./", "dangle/."] {
            assert!(check(&d.root, &at(p)).is_err(), "{p}");
        }
    }

    /// Past the check, a confined write still refuses a link as its last component.
    #[cfg(unix)]
    #[test]
    fn a_confined_write_does_not_follow_a_final_link() {
        let d = dirs("nofollow");
        let link = d.root.join("swapped");
        std::os::unix::fs::symlink(d.outside.join("secret.txt"), &link).unwrap();
        assert!(write_file(&link, b"PWNED", Some(&d.root)).is_err());
        let kept = std::fs::read_to_string(d.outside.join("secret.txt")).unwrap();
        assert_eq!(kept, "secret\n");
        write_file(&d.root.join("plain.txt"), b"ok", Some(&d.root)).unwrap();
        assert_eq!(
            std::fs::read_to_string(d.root.join("plain.txt")).unwrap(),
            "ok"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_workspace_root_still_works() {
        let d = dirs("rootlink");
        let link = d.base.join("ws-link");
        std::os::unix::fs::symlink(&d.root, &link).unwrap();
        assert_eq!(check(&link, &at("a.txt")), Ok(()));
        assert!(check(&link, &at("../outside/secret.txt")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn non_regular_files_are_refused() {
        let d = dirs("fifo");
        let fifo = d.root.join("pipe");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(made.success());
        assert_eq!(
            check(&d.root, &at("pipe")).unwrap_err(),
            "not a regular file: pipe"
        );
        assert!(
            check(&d.root, &at("/dev/zero")).is_err(),
            "device outside the workspace"
        );
    }

    #[test]
    fn files_over_the_cap_are_refused_and_at_the_cap_pass() {
        let d = dirs("size");
        let f = std::fs::File::create(d.root.join("big.log")).unwrap();
        f.set_len(READ_FILE_CAP_BYTES + 1).unwrap();
        let e = check(&d.root, &at("big.log")).unwrap_err();
        assert!(e.contains("larger than"), "{e}");
        f.set_len(READ_FILE_CAP_BYTES).unwrap();
        assert_eq!(check(&d.root, &at("big.log")), Ok(()));
    }

    #[test]
    fn an_empty_allow_list_offers_no_tools() {
        let d = dirs("empty");
        assert!(
            Registry::confined(d.root.clone(), &[])
                .builtin_names()
                .is_empty()
        );
        assert!(
            !Registry::new(d.root.clone(), &[])
                .builtin_names()
                .is_empty(),
            "interactive default unchanged"
        );
        let only: Vec<String> = vec!["read".into(), "search".into()];
        assert_eq!(
            Registry::confined(d.root.clone(), &only).builtin_names(),
            ["search", "read"]
        );
    }

    /// A confined run's shell commands keep only a few variables: the test process holds
    /// cargo's, and none of them reaches the command.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_confined_shell_gets_a_scrubbed_environment() {
        assert!(
            std::env::var_os("CARGO_MANIFEST_DIR").is_some(),
            "precondition"
        );
        let d = dirs("env");
        let o = Registry::confined(d.root.clone(), &["bash".into()])
            .run("bash", &json!({ "command": "env" }))
            .await;
        assert!(o.ok, "{}", o.output);
        assert!(!o.output.contains("CARGO"), "{}", o.output);
        assert!(o.output.contains("PATH="), "{}", o.output);
        let o = Registry::new(d.root.clone(), &["bash".into()])
            .run("bash", &json!({ "command": "env" }))
            .await;
        assert!(
            o.output.contains("CARGO"),
            "interactive runs keep the environment"
        );
    }

    /// A confined run's curl gets only the shell's variables and the proxy and CA settings: a
    /// planted token and cargo's variables do not reach the child.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_confined_curl_gets_only_the_shell_and_proxy_variables() {
        use crate::tools::bash::{CURL_ENV, SHELL_ENV, keep_only};
        let d = dirs("curlenv");
        let curl = Registry::confined(d.root.clone(), &["web_fetch".into()]).curl();
        let set: Vec<String> = curl
            .as_std()
            .get_envs()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert!(set.iter().any(|k| k == "PATH"), "{set:?}");
        for k in &set {
            assert!(
                SHELL_ENV.contains(&k.as_str()) || CURL_ENV.contains(&k.as_str()),
                "{k}"
            );
        }
        let mut env = tokio::process::Command::new("/usr/bin/env");
        env.env("RE_API_TOKEN", "planted-0451");
        keep_only(&mut env, &[SHELL_ENV, CURL_ENV]);
        let out = String::from_utf8(env.output().await.unwrap().stdout).unwrap();
        assert!(
            !out.contains("planted-0451") && !out.contains("CARGO"),
            "{out}"
        );
        assert!(out.contains("PATH="), "{out}");
        let open = Registry::new(d.root.clone(), &["web_fetch".into()]).curl();
        assert_eq!(
            open.as_std().get_envs().count(),
            0,
            "interactive: inherited as before"
        );
    }

    /// What a confined command starts in the background dies with it when it times out.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_confined_commands_background_processes_die_with_it() {
        let d = dirs("pgroup");
        let o = Registry::confined(d.root.clone(), &["bash".into()])
            .run(
                "bash",
                &json!({ "command": "sleep 30 & echo $! > pid.txt; wait", "timeout": 1 }),
            )
            .await;
        assert!(!o.ok && o.output.contains("timed out"), "{}", o.output);
        let pid: libc::pid_t = std::fs::read_to_string(d.root.join("pid.txt"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let gone = (0..40).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            // SAFETY: signal 0 only checks that the process exists.
            (unsafe { libc::kill(pid, 0) }) != 0
        });
        assert!(gone, "the background sleep outlived the command");
    }

    /// A dropped tool call (a cancelled turn) kills the command's background processes too.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_dropped_commands_background_processes_die_with_it() {
        let d = dirs("pgdrop");
        let reg = Registry::confined(d.root.clone(), &["bash".into()]);
        let args = json!({ "command": "sleep 30 & echo $! > pid.txt; wait", "timeout": 60 });
        let run = reg.run("bash", &args);
        let _ = tokio::time::timeout(std::time::Duration::from_millis(500), run).await;
        let pid: libc::pid_t = std::fs::read_to_string(d.root.join("pid.txt"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let gone = (0..40).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            // SAFETY: signal 0 only checks that the process exists.
            (unsafe { libc::kill(pid, 0) }) != 0
        });
        assert!(gone, "the background sleep outlived the dropped command");
    }

    #[tokio::test]
    async fn the_confined_registry_refuses_before_the_tool_runs() {
        let d = dirs("dispatch");
        let reg = Registry::confined(d.root.clone(), &["read".into(), "search".into()]);
        let o = reg.run("read", &at("../outside/secret.txt")).await;
        assert!(!o.ok && !o.output.contains("secret\n"), "{}", o.output);
        assert!(
            o.output.contains("not inside the workspace"),
            "{}",
            o.output
        );
        let o = reg
            .run(
                "search",
                &json!({ "pattern": "secret", "path": d.outside.to_str().unwrap() }),
            )
            .await;
        assert!(!o.ok, "{}", o.output);
        let o = reg
            .run("bash", &json!({ "command": "cat ../outside/secret.txt" }))
            .await;
        assert!(!o.ok && o.output.contains("not enabled"), "{}", o.output);
        let o = reg.run("read", &at("a.txt")).await;
        assert!(o.ok && o.output.contains("inside"), "{}", o.output);
        let o = reg.run("search", &json!({ "pattern": "inside" })).await;
        assert!(o.ok && !o.output.contains("secret"), "{}", o.output);
    }
}

//! The zwinger profile a worker runs under, and the pre-flight check before it starts.
//!
//! One profile per worker. It grants write on the worker's own worktree and its output
//! directory (events) and nothing else besides `/dev/null` and zwinger's per-session temp
//! directory; read on the system, the `re`
//! binary and the worker's directory (config, prompt); and no network at all: the worker
//! reaches the model over its stdin and stdout (`crate::channel`). The repository's `.git` and
//! credentials directories are denied outright. Paths are written as JSON strings, which YAML
//! 1.2 reads as double-quoted scalars, so no path can add a key or a grant.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// What `re` and the programs its shell starts need to read on Linux, each granted when it
/// exists (`read_if_present`). Never all of `/etc`: Landlock cannot take a deny out of a
/// granted tree, so a deny under it (a token file, say) would make zwinger refuse the profile,
/// and the worker could read every file there that its user can. The CA roots are needed
/// without any network: building the HTTP client fails when it finds none.
const LINUX_READ: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/etc/ld.so.cache",
    "/etc/localtime",
    "/etc/ssl/certs",
    "/etc/ssl/cert.pem",
    "/etc/ssl/ca-bundle.pem",
    "/etc/pki/tls/certs",
    "/etc/pki/ca-trust/extracted",
];

/// The same on macOS, where Seatbelt honours a deny inside a granted tree.
pub(crate) const MACOS_READ: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/etc",
    "/System",
    "/Library",
    "/private/etc",
];

fn system_read(linux: bool) -> &'static [&'static str] {
    if linux { LINUX_READ } else { MACOS_READ }
}

/// Denied even where a broader read would cover them. They may be missing: a host need not have
/// them, and they stay denied if someone creates them later.
pub(crate) const DENY_READ: &[&str] = &["~/.ssh", "~/.aws", "~/.gnupg", "~/Library/Keychains"];

/// Those of [`DENY_READ`] that are missing in `home`, by their full path.
fn missing_in(home: &Path) -> Vec<PathBuf> {
    DENY_READ
        .iter()
        .map(|p| home.join(p.trim_start_matches("~/")))
        .filter(|p| is_missing(p))
        .collect()
}

/// Name the missing ones, so that a wrong home directory shows.
pub fn name_missing() {
    let Some(home) = home() else {
        tracing::warn!("worker: this user has no home directory in the user database");
        return;
    };
    let missing = missing_in(&home);
    if !missing.is_empty() {
        tracing::warn!(paths = ?missing, "worker: always denied, but missing here");
    }
}

/// Whether nothing is or can be at `p`. A path this user may not look at is not missing.
pub(super) fn is_missing(p: &Path) -> bool {
    use std::io::ErrorKind::{InvalidFilename, InvalidInput, NotADirectory, NotFound};
    p.metadata().is_err_and(|e| {
        matches!(
            e.kind(),
            NotFound | NotADirectory | InvalidFilename | InvalidInput
        )
    })
}

/// This user's home as zwinger reads it for `~`: from the user database, not from `$HOME`.
#[cfg(unix)]
pub(crate) fn home() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut buf = vec![0; 1 << 16];
    // SAFETY: an all-zero passwd (null pointers and integers) is a valid value.
    let mut user: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found = std::ptr::null_mut();
    // SAFETY: every pointer is valid for the call, and `buf.len()` is the size of `buf`.
    let failed = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            &mut user,
            buf.as_mut_ptr(),
            buf.len(),
            &mut found,
        )
    };
    if failed != 0 || found.is_null() || user.pw_dir.is_null() {
        return None;
    }
    // SAFETY: on success `pw_dir` is a C string inside `buf`, which is still alive.
    let dir = unsafe { std::ffi::CStr::from_ptr(user.pw_dir) };
    Some(std::ffi::OsStr::from_bytes(dir.to_bytes()).into())
}

#[cfg(not(unix))]
pub(crate) fn home() -> Option<PathBuf> {
    dirs::home_dir()
}

/// A deny entry must name one path as it is written: `*`, `?`, `[`, `{` and `..` are refused.
/// The reason leaves the path out: the caller knows whether it may be shown.
pub(super) fn literal(p: &Path) -> std::result::Result<(), &'static str> {
    if p.to_string_lossy().contains(['*', '?', '[', '{']) {
        return Err("is a pattern; a denied path must be one literal path");
    }
    if p.components().any(|c| c == std::path::Component::ParentDir) {
        return Err("has a `..`; name the path itself");
    }
    Ok(())
}

/// What one worker's profile grants.
pub struct ProfileSpec<'a> {
    /// The worker's git worktree: its only write grant.
    pub worktree: &'a Path,
    /// The repository's `.git` directory, denied: the worker never runs git (the parent
    /// commits for it), and `.git/config` may hold remote credentials.
    pub git_dir: &'a Path,
    /// Further read grants: the `re` binary and the worker's directory.
    pub reads: Vec<PathBuf>,
    /// The worker's output directory, for its events file: its second write grant.
    pub out: &'a Path,
    /// Further files to deny, such as the provider's token file.
    pub deny: Vec<PathBuf>,
}

/// The profile text for `spec`.
pub fn render(spec: &ProfileSpec) -> Result<String> {
    let system = system_read(cfg!(target_os = "linux"));
    let system: Vec<String> = system.iter().map(|s| quote_str(s)).collect();
    let mut read = Vec::new();
    for p in &spec.reads {
        read.push(quote(p)?);
    }
    let mut deny: Vec<String> = DENY_READ.iter().map(|s| quote_str(s)).collect();
    for p in std::iter::once(spec.git_dir).chain(spec.deny.iter().map(PathBuf::as_path)) {
        if let Err(why) = literal(p) {
            bail!("deny: {} {why}", p.display());
        }
        deny.push(quote(p)?);
    }
    Ok(format!(
        "name: re-worker\n\
         read_if_present: [{}]\n\
         read: [{}]\n\
         session_tmp: true\n\
         write: [{}, {}, \"/dev/null\"]\n\
         deny_read: [{}]\n\
         network:\n  mode: none\n",
        system.join(", "),
        read.join(", "),
        quote(spec.worktree)?,
        quote(spec.out)?,
        deny.join(", "),
    ))
}

pub(crate) fn quote_str(s: &str) -> String {
    serde_json::Value::String(s.to_string()).to_string()
}

/// `p` as a JSON string: absolute, UTF-8, no control characters.
pub(crate) fn quote(p: &Path) -> Result<String> {
    let Some(s) = p.to_str() else {
        bail!("profile: path is not UTF-8: {}", p.display());
    };
    if !p.is_absolute() {
        bail!("profile: path is not absolute: {s}");
    }
    if s.chars().any(char::is_control) {
        bail!("profile: path has a control character: {s:?}");
    }
    Ok(quote_str(s))
}

/// Write `text` as `dir/profile.yaml`; the file must not exist yet.
pub fn write(dir: &Path, text: &str) -> Result<PathBuf> {
    use std::io::Write;
    let path = dir.join("profile.yaml");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .with_context(|| format!("profile: create {}", path.display()))?;
    f.write_all(text.as_bytes())?;
    Ok(path)
}

/// The parts of `zwinger check --format json` (schema `zwinger-check/1`) a worker needs.
#[derive(Debug, Deserialize)]
pub struct Check {
    pub schema: String,
    /// `ok`, `unmet` or `refused`.
    pub result: String,
    pub refusal: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub requires: Vec<Require>,
}

#[derive(Debug, Deserialize, serde::Serialize)]
pub struct Require {
    pub access: String,
    pub path: String,
    pub allowed: bool,
    #[serde(default)]
    pub reason: String,
}

impl Check {
    /// Ok when zwinger would confine and refuses every one of the `asked` accesses: the
    /// pre-flight proof that the denied paths stay out of the worker's reach.
    pub fn refuses_all(&self, asked: usize) -> Result<()> {
        if self.schema != "zwinger-check/1" {
            bail!("zwinger check: unknown schema {}", self.schema);
        }
        if self.result == "refused" {
            bail!(
                "zwinger refuses the profile: {}",
                self.refusal.as_deref().unwrap_or("no reason given")
            );
        }
        let allowed: Vec<String> = self
            .requires
            .iter()
            .filter(|r| r.allowed)
            .map(|r| format!("{} {}", r.access, r.path))
            .collect();
        if !allowed.is_empty() {
            bail!("the profile does not deny: {}", allowed.join("; "));
        }
        if self.requires.len() != asked {
            bail!(
                "zwinger check answered {} of {asked} denied accesses",
                self.requires.len()
            );
        }
        Ok(())
    }

    /// Ok when zwinger would confine and every required access is granted.
    pub fn verdict(&self) -> Result<()> {
        if self.schema != "zwinger-check/1" {
            bail!("zwinger check: unknown schema {}", self.schema);
        }
        match self.result.as_str() {
            "ok" if self.requires.iter().all(|r| r.allowed) => Ok(()),
            "refused" => bail!(
                "zwinger refuses the profile: {}",
                self.refusal.as_deref().unwrap_or("no reason given")
            ),
            _ => {
                let unmet: Vec<String> = self
                    .requires
                    .iter()
                    .filter(|r| !r.allowed)
                    .map(|r| format!("{} {}: {}", r.access, r.path, r.reason))
                    .collect();
                bail!("the profile does not grant: {}", unmet.join("; "))
            }
        }
    }
}

/// Run `zwinger check PROFILE --format json` with `requires` (`read:PATH`, `write:PATH`).
pub async fn check(zwinger: &Path, profile: &Path, requires: &[String]) -> Result<Check> {
    let mut cmd = tokio::process::Command::new(zwinger);
    cmd.arg("check").arg(profile).args(["--format", "json"]);
    for r in requires {
        cmd.arg("--require").arg(r);
    }
    let out = cmd
        .output()
        .await
        .with_context(|| format!("run {}", zwinger.display()))?;
    let text = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(text.trim()).with_context(|| {
        format!(
            "zwinger check (exit {:?}) printed no zwinger-check/1 record: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        )
    })
}

#[cfg(test)]
#[path = "profile_tests.rs"]
mod tests;

//! `re confined`: the text interface on this Mac, started inside zwinger, in a clone of its own.
//!
//! The whole of re runs in the sandbox, so every tool, shell command and language server the
//! model starts is held to one profile: it writes in the session's clone and nowhere else,
//! reads the system and the toolchains, and connects to one local port only: this part's relay
//! to the model server ([`relay`]), or to a hosted model whose key stays out here ([`hosted`]).
//!
//! This part runs outside. It clones the user's repository into a new folder, writes the
//! profile and a config for the session, asks zwinger what they allow, and starts the session
//! only when every answer is the expected one. Afterwards the folder is untrusted: this part
//! starts no program on it except through zwinger, and prints how to fetch the work into the
//! user's own clone.
//!
//! macOS only: on Linux zwinger refuses a profile that names loopback ports.
//!
//! What the session gets is written out, not filtered: a config with the model settings only
//! (no token, no MCP server, no Copilot login) and the environment variables in [`KEEP_ENV`].

use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::config::Config;
use crate::worker::profile;

mod hosted;
mod relay;
mod terminal;

pub use hosted::ConfinedConfig;
use hosted::Hosted;
use relay::Upstream;
use terminal::{agreed, say};

/// Toolchains, read only. Single files where a credential lies beside them. The user's git config
/// is not here: it can hold a login.
const TOOLS_READ: &[&str] = &[
    "/opt/homebrew",
    "~/.cargo/bin",
    "~/.cargo/registry",
    "~/.cargo/git",
    "~/.rustup",
    "~/.config/git/ignore",
    "~/.config/git/attributes",
];

/// Cargo reads it, and it can hold a login: granted only when [`plain`] finds none.
const CARGO_CONFIG: &str = "~/.cargo/config.toml";

/// Denied beside [`profile::DENY_READ`], should a project or a toolchain path ever hold them.
const DENY_FILES: &[&str] = &[
    "~/.cargo/credentials",
    "~/.cargo/credentials.toml",
    "~/.git-credentials",
    "~/.gitconfig",
    "~/.config/git/config",
    "~/.config/git/credentials",
    "~/.config/gh",
    "~/.netrc",
    "~/.npmrc",
    // Where Homebrew's services keep their data.
    "/opt/homebrew/var",
    "/usr/local/var",
];

/// What the session inherits. A token in the caller's environment is not on the list.
const KEEP_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "COLORTERM",
    "TERM_PROGRAM",
];

/// Set for the session's git: its commits say who made them, and need no signing key.
const GIT_ENV: &[(&str, &str)] = &[
    ("GIT_AUTHOR_NAME", "re (confined session)"),
    ("GIT_AUTHOR_EMAIL", "re@localhost"),
    ("GIT_COMMITTER_NAME", "re (confined session)"),
    ("GIT_COMMITTER_EMAIL", "re@localhost"),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_COUNT", "1"),
    ("GIT_CONFIG_KEY_0", "commit.gpgsign"),
    ("GIT_CONFIG_VALUE_0", "false"),
];

/// Run in the sandbox after the session, with the name of its branch as `$0`: the fetch brings
/// that branch only, wherever the agent worked.
const COMMIT_REST: &str = "git add -A && { git diff --cached --quiet || \
    git commit -q --no-verify -m 'Changes left uncommitted at the end of the session'; } \
    && git update-ref \"refs/heads/$0\" HEAD";

/// The session wrote what that commit runs, so it may never end.
const COMMIT_LIMIT: Duration = Duration::from_secs(60);

#[derive(clap::Args)]
pub struct ConfinedArgs {
    /// Only say what the session could reach; start nothing
    #[arg(long)]
    check: bool,
    /// The zwinger to use (default: the first one in $PATH)
    #[arg(long, value_name = "PATH")]
    zwinger: Option<PathBuf>,
    /// Where the sessions' folders go (default: ~/.local/state/re/confined)
    #[arg(long, value_name = "DIR")]
    state_dir: Option<PathBuf>,
}

/// Everything one session is made of, all paths resolved.
struct Session {
    /// The top of the user's own clone; the session gets no access to it.
    source: PathBuf,
    /// Holds the profile and the config; the session reads it and cannot write it.
    dir: PathBuf,
    /// The session's clone, `dir/work`: its write grant.
    work: PathBuf,
    /// Names the folder, the session's branch and the one the user fetches into: a name from
    /// re, never from the session.
    name: String,
    re_bin: PathBuf,
    zwinger: PathBuf,
    /// The relay's.
    port: u16,
    home: PathBuf,
    cargo_config: bool,
    /// Every configured provider's key file: denied, and asked about.
    key_files: Vec<PathBuf>,
}

pub async fn run(args: ConfinedArgs, config: Option<PathBuf>, new: bool) -> Result<()> {
    let cfg = Config::load(&crate::config::config_path(config.as_deref())?)?;
    if !cfg.server.api_token.is_empty() {
        bail!("[server] api_token is set; a confined session gets no token, so remove it");
    }
    let home = profile::home().context("this user has no home directory")?;
    let state = args.state_dir.clone();
    let state = state.unwrap_or_else(|| home.join(".local/state/re/confined"));
    let hosted = hosted::open(&cfg, &home, &state)?;
    let local = match hosted {
        Some(_) => String::new(),
        None => local_server(&cfg.server.url)?,
    };
    let keys = key_files(&cfg)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let mut s = prepare(&args, home, &state, port)?;
    s.key_files = keys;
    let mut session = session_config(&cfg, port);
    let up = match hosted {
        Some(mut h) => {
            h.work = s.work.clone();
            use_hosted(&mut session, &h);
            Upstream::Hosted(Arc::new(h))
        }
        None => Upstream::Local(local),
    };
    let profile = replace(&s.dir, "profile.yaml", &render(&s)?)?;
    let config = s.dir.join("config.toml");
    Config::save(&config, &session)?;
    verify(&s, &profile).await?;
    if args.check {
        println!("{}", reach(&s, &up));
        return Ok(());
    }
    if !ready(&s, &cfg, &up)? {
        return Ok(());
    }
    clone(&s)?;
    // Before the session, so that it is there however the session ends.
    replace(&s.dir, "fetch.txt", &farewell(&s))?;

    let mut re = confined(&s, &profile);
    re.arg(&s.re_bin).arg("--config").arg(&config);
    if new {
        re.arg("--new");
    }
    let relay = tokio::spawn(relay::serve(listener, up.clone()));
    let ended = until_end(re).await;
    relay.abort();
    finish(&s, &profile, &up, ended?).await
}

/// Run the session to its end; `None` when the window was closed. The terminal is usable
/// afterwards, whatever ended it.
async fn until_end(mut re: tokio::process::Command) -> Result<Option<ExitStatus>> {
    let (before, closed) = (terminal::Before::save(), closed()?);
    let mut re = re.spawn().context("cannot start zwinger")?;
    let ended = tokio::select! {
        r = re.wait() => Some(r?),
        () = closed => {
            stop(&mut re).await;
            None
        }
    };
    if !ended.is_some_and(|e| e.success()) {
        before.restore();
    }
    Ok(ended)
}

/// Resolves when the terminal's window is closed or re is told to end. From the call on, neither
/// ends this process, so that it can commit the work.
#[cfg(unix)]
fn closed() -> Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut hangup = signal(SignalKind::hangup())?;
    let mut end = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = hangup.recv() => {}
            _ = end.recv() => {}
        }
    })
}

#[cfg(not(unix))]
fn closed() -> Result<impl Future<Output = ()>> {
    Ok(std::future::pending())
}

/// Say what is different in this session; for a hosted model, ask first.
fn ready(s: &Session, cfg: &Config, up: &Upstream) -> Result<bool> {
    if let Upstream::Hosted(h) = up {
        if !agreed(&h.question(&s.source)?)? {
            println!("Nothing was started.");
            return Ok(false);
        }
    }
    if cfg.copilot.enabled {
        println!("GitHub Copilot is off in a confined session.");
    }
    if !s.cargo_config {
        println!("{CARGO_CONFIG} may hold a login, so the session cannot read it or run cargo.");
    }
    Ok(true)
}

/// Commit what is left, and say where the work is and what it cost.
async fn finish(
    s: &Session,
    profile: &Path,
    up: &Upstream,
    ended: Option<ExitStatus>,
) -> Result<()> {
    let saved = commit_rest(s, profile, COMMIT_LIMIT).await;
    let mut text = farewell(s);
    if let Err(e) = saved {
        text += &format!("What the agent had not committed is not in the fetch: {e:#}\n");
    }
    if let Upstream::Hosted(h) = up {
        text += &format!("\n{}\n", h.bill());
    }
    say(&text);
    // For a window that is gone.
    replace(&s.dir, "fetch.txt", &text)?;
    match ended.map(|e| (e.code(), e)) {
        None | Some((Some(0), _)) => Ok(()),
        Some((Some(75), _)) => bail!("zwinger could not end every process of the session"),
        Some((_, e)) => bail!("the session ended with {e}"),
    }
}

/// The session knows a hosted model by its name and the relay's password only.
fn use_hosted(c: &mut Config, h: &Hosted) {
    c.model.name = h.model.clone();
    c.agent.scout_model = String::new();
    // Set for the local model, and it would replace the hosted one's context.
    c.model.max_tokens = None;
    c.server.api_token = h.password.clone();
}

/// Find everything the session is made of, and make its folder.
fn prepare(args: &ConfinedArgs, home: PathBuf, state: &Path, port: u16) -> Result<Session> {
    let source = top(&std::env::current_dir()?)?;
    let re_bin = std::env::current_exe()?.canonicalize()?;
    let zwinger = find_zwinger(args.zwinger.clone())?;
    let name = if args.check {
        "check".to_string()
    } else {
        session_name(&source)
    };
    let (dir, work) = folders(state, &name, args.check)?;
    Ok(Session {
        source,
        dir,
        work,
        name,
        re_bin,
        zwinger,
        port,
        cargo_config: plain(&in_home(&home, CARGO_CONFIG)),
        home,
        key_files: Vec::new(),
    })
}

/// The key files of all providers, also of those this session does not use. The key of one
/// that cannot be found could lie where the session reads, so that is an error.
fn key_files(cfg: &Config) -> Result<Vec<PathBuf>> {
    let mut all = Vec::new();
    for p in &cfg.providers {
        if !p.token_file.trim().is_empty() && p.token_path().is_none() {
            bail!("provider {}: cannot find token_file", p.name);
        }
        let files = crate::worker::cli::denied(std::slice::from_ref(p), &[])?;
        // The reason would show the path.
        if files.iter().any(|f| profile::quote(f).is_err()) {
            bail!(
                "provider {}: the path of token_file has a character no profile can name",
                p.name
            );
        }
        all.extend(files);
    }
    Ok(all)
}

fn in_home(home: &Path, p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => p.into(),
    }
}

/// Whether cargo's config file is missing, or readable without a word or an address that can come
/// with a login. The session would read the text, so comments count too.
fn plain(file: &Path) -> bool {
    const HOLDS: &[&str] = &[
        "token",
        "secret",
        "password",
        "credential",
        "proxy",
        "env",
        "://",
    ];
    match std::fs::read_to_string(file) {
        Ok(text) => {
            let text = text.to_lowercase();
            !HOLDS.iter().any(|h| text.contains(h))
        }
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Commit in the sandbox what the session left. The session chose what runs here, so it gets no
/// terminal, its output is dropped, and it has `limit` to end.
async fn commit_rest(s: &Session, profile: &Path, limit: Duration) -> Result<()> {
    let still = s.work.symlink_metadata().is_ok_and(|m| m.is_dir());
    if !still || s.work.canonicalize()? != s.work {
        bail!("the session's folder was replaced");
    }
    verify(s, profile).await?;
    let mut cmd = confined(s, profile);
    cmd.args(["/bin/sh", "-c", COMMIT_REST, &s.name]);
    cmd.stdin(Stdio::null()).stdout(Stdio::null());
    cmd.stderr(Stdio::null()).kill_on_drop(true);
    #[cfg(unix)]
    // SAFETY: setsid is async-signal-safe. Without a terminal of its own, /dev/tty is closed too.
    unsafe {
        cmd.pre_exec(|| match libc::setsid() {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    let mut child = cmd.spawn()?;
    let Ok(done) = tokio::time::timeout(limit, child.wait()).await else {
        stop(&mut child).await;
        bail!("the last commit took too long");
    };
    let done = done?;
    if !done.success() {
        bail!("the last commit failed ({done})");
    }
    Ok(())
}

/// Ask zwinger to end, so that it ends what it started; kill it when it does not.
async fn stop(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: plain syscall; the child is not reaped yet, so the pid is still its own.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        if tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .is_ok()
        {
            return;
        }
    }
    let _ = child.kill().await;
}

/// What `--check` says, once zwinger has confirmed it.
fn reach(s: &Session, up: &Upstream) -> String {
    let ask = match up {
        Upstream::Local(server) => format!("{server} for its models and for chat answers"),
        Upstream::Hosted(h) => format!("{} for chat answers, for {} at most", h.label(), h.limit()),
    };
    format!(
        "zwinger accepts the profile and refuses what re expects it to. A session here could:\n  \
         write   its own clone of {}, and a temporary folder\n  \
         read    the system, Homebrew, ~/.cargo and ~/.rustup without logins\n  \
         ask     {ask}\n\
         It could not read or write any other file, your own clone included.\n\
         Profile: {}",
        s.source.display(),
        s.dir.join("profile.yaml").display(),
    )
}

/// The top folder of the repository that holds `at`, which must have a commit to start from.
fn top(at: &Path) -> Result<PathBuf> {
    let out = git(at, &["rev-parse", "--show-toplevel", "--verify", "HEAD"])
        .context("re confined starts inside a git repository with at least one commit")?;
    let top = out.lines().next().unwrap_or_default();
    Ok(Path::new(top).canonicalize()?)
}

/// Git outside the sandbox: only in the user's own clone, or in a new one before its session.
/// Without the user's `GIT_*` variables, which can point any git call at another repository.
fn git_at(at: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new("git");
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }
    cmd.arg("-C").arg(at);
    cmd
}

fn git(at: &Path, args: &[&str]) -> Result<String> {
    let out = git_at(at).args(args).output().context("run git")?;
    if !out.status.success() {
        bail!("git: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8(out.stdout)?)
}

/// `re-<project>-<seconds>`, safe in a path and a branch name.
fn session_name(source: &Path) -> String {
    let base = source.file_name().unwrap_or_default().to_string_lossy();
    let safe = |c: char| c.is_ascii_alphanumeric() || c == '-';
    let base: String = base
        .chars()
        .map(|c| if safe(c) { c } else { '-' })
        .collect();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let secs = now.unwrap_or_default().as_secs();
    format!("re-{base}-{secs}")
}

/// The session's folder and the empty one in it for its clone. A session never gets a folder
/// another one used; only `--check`, which starts nothing, uses its own again.
fn folders(state: &Path, name: &str, again: bool) -> Result<(PathBuf, PathBuf)> {
    let work = state.join(name).join("work");
    if !again && state.join(name).exists() {
        bail!("{} exists already", state.join(name).display());
    }
    std::fs::create_dir_all(&work).with_context(|| format!("create {}", work.display()))?;
    let work = work.canonicalize()?;
    // The config in there holds the relay's password.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(state.join(name), std::fs::Permissions::from_mode(0o700))?;
    }
    Ok((state.join(name).canonicalize()?, work))
}

/// Clone the user's branch into the session's folder. `--no-local` copies through git's
/// transport: a hard-linked object file would be the user's own. The user's git config stays out,
/// as in the session, so that both see the same file contents.
fn clone(s: &Session) -> Result<()> {
    if !git(&s.source, &["status", "--porcelain"])?.is_empty() {
        println!("Changes you have not committed are not in the session.");
    }
    let mut cmd = git_at(&s.source);
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null");
    cmd.args(["clone", "--quiet", "--no-local", "--single-branch"]);
    cmd.args(["--no-tags", "--origin", "origin", "--"]);
    let done = cmd.arg(&s.source).arg(&s.work).status();
    if !done.context("run git clone")?.success() {
        bail!("git clone failed");
    }
    // Still untouched by any session. Without a remote, nothing in it names a place to push to.
    git(&s.work, &["remote", "remove", "origin"])?;
    git(&s.work, &["checkout", "--quiet", "-b", &s.name])?;
    std::fs::write(s.work.join(".git/info/exclude"), ".DS_Store\n")?;
    Ok(())
}

/// What the user reads afterwards: where the work is and how to look at it.
fn farewell(s: &Session) -> String {
    let (work, name) = (sh_quote(&s.work), &s.name);
    format!(
        "\nThe session worked in {work}\n\
         Treat that folder as untrusted: do not open, build or use git in it.\n\n\
         To see its work, in your own clone:\n\n  \
         cd {}\n  \
         git fetch --no-tags --no-recurse-submodules {work} {name}:refs/heads/{name}\n  \
         git log HEAD..{name}\n  \
         git diff HEAD...{name}\n\n\
         Read the changes before you build or push them.\n",
        sh_quote(&s.source),
    )
}

fn sh_quote(p: &Path) -> String {
    format!("'{}'", p.display().to_string().replace('\'', "'\\''"))
}

/// The model server on this machine, as `http://host:port`. Any other server is refused, and so
/// is an address with anything more in it, a password for example.
fn local_server(url: &str) -> Result<String> {
    let u = reqwest::Url::parse(url.trim()).context("[server] url")?;
    let host = u.host_str().unwrap_or_default();
    let local = ["127.0.0.1", "localhost", "[::1]"].contains(&host);
    let server = format!("http://{host}:{}", u.port().unwrap_or_default());
    if !local || u.port().is_none() || u.as_str().trim_end_matches('/') != server {
        bail!("[server] url must be a model server on this Mac, such as http://127.0.0.1:1234");
    }
    Ok(server)
}

fn find_zwinger(given: Option<PathBuf>) -> Result<PathBuf> {
    let found = match given {
        Some(p) => Some(p),
        None => std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path)
                .map(|d| d.join("zwinger"))
                .find(|p| p.is_file())
        }),
    };
    let p = found.context("zwinger is not in $PATH; install it or name it with --zwinger")?;
    p.canonicalize()
        .with_context(|| format!("zwinger at {}", p.display()))
}

/// Write `dir/name` through a rename, so a second start never reads half a file.
fn replace(dir: &Path, name: &str, text: &str) -> Result<PathBuf> {
    let path = dir.join(name);
    let tmp = dir.join(format!("{name}.{}", std::process::id()));
    std::fs::write(&tmp, text).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, &path).with_context(|| format!("write {}", path.display()))?;
    Ok(path)
}

fn render(s: &Session) -> Result<String> {
    let list = |v: &[&str]| -> Vec<String> { v.iter().map(|p| profile::quote_str(p)).collect() };
    let mut reads = list(profile::MACOS_READ);
    reads.extend(list(TOOLS_READ));
    let mut deny = list(profile::DENY_READ);
    let cargo = if s.cargo_config {
        &mut reads
    } else {
        &mut deny
    };
    cargo.push(profile::quote_str(CARGO_CONFIG));
    deny.extend(list(DENY_FILES));
    for key in &s.key_files {
        deny.push(profile::quote(key)?);
    }
    Ok(format!(
        "name: re-confined\n\
         read_if_present: [{}]\n\
         read: [{}, {}]\n\
         session_tmp: true\n\
         write: [{}, \"/dev/null\"]\n\
         deny_read: [{}]\n\
         network:\n  mode: none\n  allow_loopback_ports: [{}]\n",
        reads.join(", "),
        profile::quote(&s.re_bin)?,
        profile::quote(&s.dir)?,
        profile::quote(&s.work)?,
        deny.join(", "),
        s.port,
    ))
}

/// The user's model, prompt and display settings; everything that names a secret or starts a
/// program is left at its default. Web search is off: the session has no network for it.
fn session_config(cfg: &Config, port: u16) -> Config {
    let mut c = Config {
        server: cfg.server.clone(),
        model: cfg.model.clone(),
        system: cfg.system.clone(),
        agent: cfg.agent.clone(),
        ui: cfg.ui.clone(),
        session: cfg.session.clone(),
        context: cfg.context.clone(),
        ..Config::default()
    };
    c.server.url = format!("http://127.0.0.1:{port}");
    c.server.api_token = String::new();
    c.agent
        .allow_tools
        .retain(|t| !matches!(t.as_str(), "web_fetch" | "web_search"));
    c
}

/// Ask zwinger what the profile allows; any unexpected answer is an error.
async fn verify(s: &Session, profile: &Path) -> Result<()> {
    let ask = |access: &str, p: &Path| format!("{access}:{}", p.display());
    let granted = [
        ask("write", &s.work),
        ask("read", &s.re_bin),
        ask("read", &s.dir),
    ];
    let c = profile::check(&s.zwinger, profile, &granted).await?;
    c.verdict()?;
    let mut refused = vec![
        ask("read", &s.home),
        ask("write", &s.home),
        ask("write", &s.dir),
        ask("write", &s.re_bin),
        ask("write", &s.zwinger),
        ask("read", &s.source),
        ask("write", &s.source),
    ];
    for p in profile::DENY_READ.iter().chain(DENY_FILES) {
        let p = in_home(&s.home, p);
        refused.extend([ask("read", &p), ask("write", &p)]);
    }
    for key in &s.key_files {
        refused.extend([ask("read", key), ask("write", key)]);
    }
    let no = profile::check(&s.zwinger, profile, &refused).await?;
    no.refuses_all(refused.len())
}

/// `zwinger run PROFILE --` in the session's clone, with nothing inherited but [`KEEP_ENV`].
fn confined(s: &Session, profile: &Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(&s.zwinger);
    cmd.arg("run").arg(profile).arg("--").current_dir(&s.work);
    cmd.env_clear();
    for k in KEEP_ENV {
        if let Some(v) = std::env::var_os(k) {
            cmd.env(k, v);
        }
    }
    cmd.envs(GIT_ENV.iter().copied());
    cmd
}

#[cfg(test)]
#[path = "confined_tests.rs"]
mod tests;

//! Built-in file tools (search/read/write/edit) + dispatch for MCP tools.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde_json::{Value, json};

use crate::diff;
use crate::mcp::McpServer;

const SEARCH_MAX_RESULTS_CAP: usize = 500;
const READ_FILE_CAP_BYTES: u64 = 1_000_000; // skip files larger than ~1 MB in search
const OUTPUT_CAP_CHARS: usize = 30_000; // hard cap on any tool output
const BASH_DEFAULT_TIMEOUT_SECS: u64 = 60;
const BASH_MAX_TIMEOUT_SECS: u64 = 300;
const BASH_STREAM_CAP_CHARS: usize = 8_000; // per-stream cap, before the global OUTPUT_CAP_CHARS

pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// Result of executing one tool call. `output` is what the model sees.
#[derive(Debug)]
pub struct ToolOutcome {
    pub ok: bool,
    pub output: String,
    /// Unified diff text when the tool mutated a file (for the TUI).
    pub diff: Option<String>,
    /// Short human summary, e.g. `edit src/main.rs +3 −1`.
    pub summary: String,
}

impl ToolOutcome {
    fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            output: format!("error: {}", msg.into()),
            diff: None,
            summary: String::new(),
        }
    }
}

pub struct Registry {
    root: PathBuf,
    builtin_specs: Vec<ToolSpec>,
    mcp_tools: Vec<(String /* server name */, crate::mcp::McpTool)>,
    mcp_servers: HashMap<String, Arc<McpServer>>,
}

impl Registry {
    pub fn new(root: PathBuf, allow_builtins: &[String]) -> Self {
        let all = builtin_specs();
        let builtin_specs: Vec<ToolSpec> = if allow_builtins.is_empty() {
            all
        } else {
            all.into_iter()
                .filter(|s| allow_builtins.iter().any(|a| a == &s.name))
                .collect()
        };
        Self {
            root,
            builtin_specs,
            mcp_tools: Vec::new(),
            mcp_servers: HashMap::new(),
        }
    }

    pub fn add_mcp(
        &mut self,
        server_name: String,
        tools: Vec<crate::mcp::McpTool>,
        client: Arc<McpServer>,
    ) {
        for t in tools {
            self.mcp_tools.push((server_name.clone(), t));
        }
        self.mcp_servers.insert(server_name, client);
    }

    /// OpenAI `tools` array entries. MCP tools are exposed as `mcp__<server>__<tool>`.
    pub fn openai_specs(&self) -> Vec<Value> {
        let mut out: Vec<Value> = self
            .builtin_specs
            .iter()
            .map(|s| json!({ "type": "function", "function": { "name": s.name, "description": s.description, "parameters": s.parameters } }))
            .collect();
        for (server, t) in &self.mcp_tools {
            out.push(json!({ "type": "function", "function": { "name": mcp_tool_name(server, &t.name), "description": format!("[MCP:{server}] {}", t.description), "parameters": t.input_schema } }));
        }
        out
    }

    /// Execute a tool call. `args` is the parsed JSON object from the model.
    pub async fn run(&self, name: &str, args: &Value) -> ToolOutcome {
        if let Some((server, mcp_tool_name)) = split_mcp_name(name) {
            return self.run_mcp(server, mcp_tool_name, args).await;
        }
        if !self.builtin_specs.iter().any(|s| s.name == name) {
            return ToolOutcome::err(format!(
                "tool `{name}` is not enabled (see agent.allow_tools)"
            ));
        }
        // clone inputs so the blocking closure is 'static (spawn_blocking)
        let root = self.root.clone();
        let args = args.clone();
        match name {
            "search" => self.sync(move || do_search(&root, &args)).await,
            "read" => self.sync(move || do_read(&root, &args)).await,
            "write" => self.sync(move || do_write(&root, &args)).await,
            "edit" => self.sync(move || do_edit(&root, &args)).await,
            "bash" => self.run_bash(&args).await,
            other => ToolOutcome::err(format!("unknown tool `{other}`")),
        }
    }

    async fn sync<
        F: FnOnce() -> Result<(String /*output*/, Option<String> /*diff*/)> + Send + 'static,
    >(
        &self,
        f: F,
    ) -> ToolOutcome {
        match tokio::task::spawn_blocking(f).await {
            Ok(Ok((output, d))) => ToolOutcome {
                ok: true,
                output: cap(&output),
                diff: d.map(|s| cap(&s)),
                summary: String::new(),
            },
            Ok(Err(e)) => ToolOutcome::err(format!("{e:#}")),
            Err(_) => ToolOutcome::err("tool execution failed (task join error)"),
        }
    }

    /// Run a shell command in the workspace root. Async-native rather than spawn_blocking:
    /// `timeout` + `kill_on_drop` manage the child process directly.
    async fn run_bash(&self, args: &Value) -> ToolOutcome {
        let command = match arg_str(args, "command") {
            Ok(c) => c.to_string(),
            Err(e) => return ToolOutcome::err(format!("{e:#}")),
        };
        if command.trim().is_empty() {
            return ToolOutcome::err("command is empty");
        }
        let timeout_secs = args
            .get("timeout")
            .and_then(Value::as_u64)
            .unwrap_or(BASH_DEFAULT_TIMEOUT_SECS)
            .max(1)
            .min(BASH_MAX_TIMEOUT_SECS);

        // Unix: /bin/sh -c. Windows: powershell.exe (5.1 ships with the OS; pwsh is
        // not assumed). -NoProfile keeps startup fast and profile side effects out.
        let mut cmd = if cfg!(windows) {
            let mut c = tokio::process::Command::new("powershell.exe");
            c.arg("-NoProfile").arg("-Command");
            c
        } else {
            let mut c = tokio::process::Command::new("/bin/sh");
            c.arg("-c");
            c
        };
        let child = match cmd
            .arg(&command)
            .current_dir(&self.root)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => return ToolOutcome::err(format!("failed to start shell: {e}")),
        };

        match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait_with_output())
            .await
        {
            Err(_) => ToolOutcome {
                ok: false,
                output: format!("error: command timed out after {}s", timeout_secs),
                diff: None,
                summary: format!("bash timed out ({}s)", timeout_secs),
            },
            Ok(Err(e)) => ToolOutcome::err(format!("shell failed: {e}")),
            Ok(Ok(out)) => {
                let code = out.status.code().unwrap_or(-1);
                let stdout = cap_stream(&String::from_utf8_lossy(&out.stdout));
                let stderr = cap_stream(&String::from_utf8_lossy(&out.stderr));
                let mut parts = vec![format!("exit code: {code}")];
                if !stdout.is_empty() {
                    parts.push(format!("stdout:\n{stdout}"));
                }
                if !stderr.is_empty() {
                    parts.push(format!("stderr:\n{stderr}"));
                }
                if parts.len() == 1 {
                    parts.push("(no output)".into());
                }
                ToolOutcome {
                    ok: code == 0,
                    output: cap(&parts.join("\n")),
                    diff: None,
                    summary: bash_summary(code, &stdout, &stderr),
                }
            }
        }
    }

    async fn run_mcp(&self, server: &str, tool: &str, args: &Value) -> ToolOutcome {
        let client = match self.mcp_servers.get(server) {
            Some(c) => c.clone(),
            None => return ToolOutcome::err(format!("unknown mcp server `{server}`")),
        };
        if !client.is_alive() {
            return ToolOutcome::err(format!("mcp server `{server}` is down"));
        }
        match client.call_tool(tool, args).await {
            Ok(text) => ToolOutcome {
                ok: true,
                output: cap(&text),
                diff: None,
                summary: format!("mcp:{server}:{tool}"),
            },
            Err(e) => ToolOutcome::err(format!("mcp {server}/{tool}: {e:#}")),
        }
    }
}

fn mcp_tool_name(server: &str, tool: &str) -> String {
    format!("mcp__{server}__{tool}")
}

/// Split `mcp__srv__tool` → (srv, tool); srv may itself contain no further underscores.
fn split_mcp_name(name: &str) -> Option<(&str, &str)> {
    let rest = name.strip_prefix("mcp__")?;
    let idx = rest.find("__")?;
    Some((&rest[..idx], &rest[idx + 2..]))
}

fn cap(s: &str) -> String {
    if s.chars().count() <= OUTPUT_CAP_CHARS {
        s.to_string()
    } else {
        let t: String = s.chars().take(OUTPUT_CAP_CHARS).collect();
        format!("{t}\n… [output truncated at {} chars]", OUTPUT_CAP_CHARS)
    }
}

/// Trim trailing newlines and cap one shell stream for the model.
fn cap_stream(s: &str) -> String {
    let t = s.trim_end_matches('\n');
    if t.chars().count() <= BASH_STREAM_CAP_CHARS {
        t.to_string()
    } else {
        let head: String = t.chars().take(BASH_STREAM_CAP_CHARS).collect();
        format!("{head}\n… [truncated at {} chars]", BASH_STREAM_CAP_CHARS)
    }
}

/// One-line transcript summary for a bash call.
fn bash_summary(code: i32, stdout: &str, stderr: &str) -> String {
    if code == 0 {
        match first_nonempty(stdout) {
            "" => "(no output)".into(),
            l => first_line_capped(l, 60),
        }
    } else {
        let detail = first_nonempty(stderr);
        if detail.is_empty() {
            format!("exit {code}")
        } else {
            format!("exit {code}: {}", first_line_capped(detail, 50))
        }
    }
}

fn first_nonempty(s: &str) -> &str {
    s.lines().find(|l| !l.trim().is_empty()).unwrap_or("")
}

fn first_line_capped(s: &str, max_chars: usize) -> String {
    let t: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        format!("{t}…")
    } else {
        t
    }
}

fn resolve(root: &Path, p: &str) -> PathBuf {
    let pb = Path::new(p);
    if pb.is_absolute() {
        pb.to_path_buf()
    } else {
        root.join(pb)
    }
}

// ---- built-in specs ---------------------------------------------------------

fn builtin_specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "search".into(),
            description: "Search file contents with a regular expression. Walks the workspace respecting .gitignore, skips binary and >1MB files. Returns matches as 'path:line:text'. Use to locate code before reading or editing.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Regular expression (Rust regex syntax)."},
                    "path": {"type": "string", "description": "Directory or file to search in. Defaults to the workspace root."},
                    "glob": {"type": "string", "description": "Optional filename glob filter, e.g. '*.rs'."},
                    "max_results": {"type": "integer", "minimum": 1, "maximum": SEARCH_MAX_RESULTS_CAP}
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
        },
        ToolSpec {
            name: "read".into(),
            description: "Read a text file with line numbers. Optionally a range (start_line/end_line, 1-based inclusive). Output is capped; read ranges for large files.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "start_line": {"type": "integer", "minimum": 1},
                    "end_line": {"type": "integer", "minimum": 1}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        },
        ToolSpec {
            name: "write".into(),
            description: "Create or replace an entire file with the given content. Creates parent directories. Prefer edit for small changes to existing files.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"}
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
        },
        ToolSpec {
            name: "edit".into(),
            description: "Replace an exact text fragment in a file. old_string must occur exactly once (or set replace_all=true). Include one or two lines of surrounding context to make it unique.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "old_string": {"type": "string", "description": "Exact existing text to replace (whitespace-sensitive)."},
                    "new_string": {"type": "string"},
                    "replace_all": {"type": "boolean"}
                },
                "required": ["path", "old_string", "new_string"],
                "additionalProperties": false
            }),
        },
        ToolSpec {
            name: "bash".into(),
            description: "Run a shell command in the workspace directory (Unix: /bin/sh -c; Windows: powershell.exe) and return its exit code, stdout and stderr. Use for builds, tests, git, and anything the file tools cannot do. Commands run with your permissions; prefer non-interactive ones.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "Shell command line to execute."},
                    "timeout": {"type": "integer", "minimum": 1, "maximum": BASH_MAX_TIMEOUT_SECS, "description": "Timeout in seconds. Defaults to 60; capped at 300."}
                },
                "required": ["command"],
                "additionalProperties": false
            }),
        },
    ]
}

// ---- implementations (blocking) --------------------------------------------

fn arg_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("missing or non-string argument `{key}`"))
}

fn do_search(root: &Path, args: &Value) -> Result<(String, Option<String>)> {
    let pattern = arg_str(args, "pattern")?;
    let re = Regex::new(pattern).with_context(|| format!("invalid regex `{pattern}`"))?;
    let path = args.get("path").and_then(Value::as_str);
    let glob = args.get("glob").and_then(Value::as_str);
    let max_results = ((args
        .get("max_results")
        .and_then(Value::as_u64)
        .unwrap_or(200)) as usize)
        .min(SEARCH_MAX_RESULTS_CAP);

    let base = match path {
        Some(p) => resolve(root, p),
        None => root.to_path_buf(),
    };
    if !base.exists() {
        bail!("search path does not exist: {}", base.display());
    }

    let filter: Option<globset::GlobSet> = match glob {
        Some(g) => Some(
            globset::GlobSetBuilder::new()
                .add(globset::Glob::new(g).context("invalid glob")?)
                .build()
                .context("compiling glob")?,
        ),
        None => None,
    };

    let mut out = String::new();
    let (mut shown, mut total) = (0usize, 0usize);
    for entry in ignore::WalkBuilder::new(&base).build() {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let p = entry.path();
        if let Some(f) = &filter {
            if !f.is_match(p) {
                continue;
            }
        }
        let Ok(meta) = entry.metadata() else { continue };
        if meta.len() > READ_FILE_CAP_BYTES
            || p.extension().is_some_and(|e| {
                [
                    "png", "jpg", "jpeg", "gif", "pdf", "zip", "gz", "bin", "so", "dylib", "dll",
                    "wasm",
                ]
                .contains(&e.to_str().unwrap_or_default())
            })
        {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(p) else {
            continue;
        }; // non-utf8 → skip
        if content.get(..8192).is_some_and(|h| h.contains('\0')) {
            continue; // binary
        }
        for (i, line) in content.lines().enumerate() {
            if re.is_match(line) {
                total += 1;
                if shown < max_results {
                    let rel = p.strip_prefix(root).unwrap_or(p);
                    let t: String = line.chars().take(300).collect();
                    out.push_str(&format!("{}:{}:{}\n", rel.display(), i + 1, t));
                    shown += 1;
                }
            }
        }
    }
    if total == 0 {
        out = format!("no matches for `{pattern}`");
    } else if total > shown {
        out.push_str(&format!(
            "… [{} more matches not shown — narrow the pattern or path]",
            total - shown
        ));
    }
    Ok((out, None))
}

fn do_read(root: &Path, args: &Value) -> Result<(String, Option<String>)> {
    let p = arg_str(args, "path")?;
    let start = args
        .get("start_line")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1) as usize;
    let end = args.get("end_line").and_then(Value::as_u64);

    let path = resolve(root, p);
    let content = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            bail!("{} is not a text file", path.display());
        }
        Err(e) => return Err(anyhow!(e).context(format!("cannot read {}", path.display()))),
    };
    let head = &content[..content.len().min(8192)];
    if head.contains('\0') {
        bail!("{} is not a text file", path.display());
    }
    let lines: Vec<&str> = content.lines().collect();
    let n = lines.len();
    if n == 0 {
        return Ok(("(empty file)".into(), None));
    }
    let start = start.min(n);
    let end = end.map(|e| e as usize).unwrap_or(n).clamp(start, n);

    let mut out = String::new();
    for (idx, line) in lines.iter().enumerate().take(end).skip(start - 1) {
        let t: String = line.chars().take(500).collect();
        out.push_str(&format!("{:>6}  {}\n", idx + 1, t));
    }
    if end < n {
        out.push_str(&format!("… [showing lines {}-{} of {}]", start, end, n));
    }
    Ok((cap(&out), None))
}

fn do_write(root: &Path, args: &Value) -> Result<(String, Option<String>)> {
    let p = arg_str(args, "path")?;
    let content = arg_str(args, "content")?;
    let path = resolve(root, p);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let old = match std::fs::read_to_string(&path) {
        Ok(o) => Some(o),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(anyhow!("reading {}: {e}", path.display())),
    };
    std::fs::write(&path, content.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;

    let diff_text = old.as_ref().map(|o| diff::unified_diff(o, content));
    let (add, del) = match &old {
        Some(o) => diff::diff_stats(o, content),
        None => (content.lines().count(), 0),
    };
    let verb = if old.is_some() { "rewrote" } else { "created" };
    Ok((
        format!("{verb} {} (+{} −{})", rel(root, &path), add, del),
        diff_text.filter(|d| !d.is_empty()),
    ))
}

fn do_edit(root: &Path, args: &Value) -> Result<(String, Option<String>)> {
    let p = arg_str(args, "path")?;
    let old_string = arg_str(args, "old_string")?;
    let new_string = arg_str(args, "new_string")?;
    let replace_all = args
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if old_string.is_empty() {
        bail!("old_string is empty");
    }
    if old_string == new_string {
        bail!("old_string and new_string are identical — nothing to do");
    }

    let path = resolve(root, p);
    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("cannot read {} (does it exist?)", path.display()))?;

    let count = content.match_indices(old_string).count();
    if count == 0 {
        bail!(
            "old_string not found in {}. Read the file and copy the exact text, including whitespace.",
            rel(root, &path)
        );
    }
    if count > 1 && !replace_all {
        bail!(
            "old_string matches {} times in {}. Provide a larger unique fragment or set replace_all=true.",
            count,
            rel(root, &path)
        );
    }

    let new_content = if replace_all {
        content.replace(old_string, new_string)
    } else {
        // first occurrence only
        match content.find(old_string) {
            Some(i) => format!(
                "{}{}{}",
                &content[..i],
                new_string,
                &content[i + old_string.len()..]
            ),
            None => unreachable!(),
        }
    };

    std::fs::write(&path, new_content.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    let d = diff::unified_diff(&content, &new_content);
    let (add, del) = diff::diff_stats(&content, &new_content);
    Ok((
        format!("edited {} (+{} −{})", rel(root, &path), add, del),
        Some(d),
    ))
}

fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .map(|x| x.display().to_string())
        .unwrap_or_else(|_| p.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unique temp directory that removes itself on drop (no `tempfile` dependency).
    fn tmpdir(tag: &str) -> ManualDir {
        let d = std::env::temp_dir().join(format!(
            "re-tests-{tag}-{:?}-{}",
            std::time::SystemTime::now(),
            std::process::id()
        ));
        std::fs::create_dir_all(&d).unwrap();
        ManualDir { path: d }
    }

    struct ManualDir {
        path: PathBuf,
    }
    impl Drop for ManualDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[tokio::test]
    async fn write_then_edit_with_diff() {
        let dir = tmpdir("we");
        let reg = Registry::new(
            dir.path.clone(),
            &[
                "search".into(),
                "read".into(),
                "write".into(),
                "edit".into(),
            ],
        );

        let o = reg
            .run(
                "write",
                &json!({"path":"a.txt","content":"one\ntwo\nthree\n"}),
            )
            .await;
        assert!(o.ok, "{:?}", o.output);

        // unique fragment edit → diff with -two +TWO
        let o = reg
            .run(
                "edit",
                &json!({"path":"a.txt","old_string":"one\ntwo\n","new_string":"one\nTWO\n"}),
            )
            .await;
        assert!(o.ok, "{:?}", o.output);
        let d = o.diff.unwrap();
        assert!(d.contains("-two") && d.contains("+TWO"), "{d}");

        // non-unique without replace_all → error with count
        let o = reg
            .run("write", &json!({"path":"b.txt","content":"x\ny\nx\n"}))
            .await;
        assert!(o.ok);
        let o = reg
            .run(
                "edit",
                &json!({"path":"b.txt","old_string":"x","new_string":"z"}),
            )
            .await;
        assert!(!o.ok, "expected error: {}", o.output);
        assert!(o.output.contains("2 times"), "{}", o.output);

        // replace_all works
        let o = reg
            .run(
                "edit",
                &json!({"path":"b.txt","old_string":"x","new_string":"z","replace_all":true}),
            )
            .await;
        assert!(o.ok, "{}", o.output);

        // missing file → error mentions read
        let o = reg
            .run(
                "edit",
                &json!({"path":"nope.txt","old_string":"a","new_string":"b"}),
            )
            .await;
        assert!(!o.ok && o.output.contains("cannot read"), "{}", o.output);
    }

    #[tokio::test]
    async fn search_finds_and_respects_max() {
        let dir = tmpdir("se");
        std::fs::write(
            dir.path.join("src.rs"),
            "fn alpha() {}\nlet beta = 1;\n// gamma comment\n",
        )
        .unwrap();
        let reg = Registry::new(dir.path.clone(), &["search".into()]);
        let o = reg.run("search", &json!({"pattern":"(alpha|beta)"})).await;
        assert!(o.ok, "{}", o.output);
        assert!(
            o.output.contains("src.rs:1:") && o.output.contains("src.rs:2:"),
            "{}",
            o.output
        );
        let o = reg
            .run("search", &json!({"pattern":"[a-z]+","max_results":1}))
            .await;
        assert!(o.ok);
        assert!(o.output.contains("more matches not shown"), "{}", o.output);
        // invalid regex is a clean error
        let o = reg.run("search", &json!({"pattern":"("})).await;
        assert!(!o.ok && o.output.contains("invalid regex"), "{}", o.output);
    }

    #[tokio::test]
    async fn read_range_and_binary() {
        let dir = tmpdir("rd");
        std::fs::write(
            dir.path.join("f.txt"),
            (1..=10).map(|i| format!("line{i}\n")).collect::<String>(),
        )
        .unwrap();
        std::fs::write(dir.path.join("bin.dat"), [0u8, 1, 2, 3]).unwrap();
        let reg = Registry::new(dir.path.clone(), &["read".into()]);

        let o = reg
            .run("read", &json!({"path":"f.txt","start_line":4,"end_line":6}))
            .await;
        assert!(o.ok, "{}", o.output);
        for i in 4..=6 {
            assert!(
                o.output.contains(&format!("{:>6}  line{i}", i)),
                "{}",
                o.output
            );
        }
        assert!(!o.output.contains("line7"), "{}", o.output);
        assert!(
            o.output.contains("[showing lines 4-6 of 10]"),
            "{}",
            o.output
        );

        let o = reg.run("read", &json!({"path":"bin.dat"})).await;
        assert!(
            !o.ok && o.output.contains("not a text file"),
            "{}",
            o.output
        );

        let o = reg.run("read", &json!({"path":"missing.txt"})).await;
        assert!(!o.ok, "expected error for missing file");
    }

    #[tokio::test]
    async fn bash_runs_and_reports_exit_codes() {
        let dir = tmpdir("sh");
        std::fs::write(dir.path.join("marker.txt"), "m\n").unwrap();
        let reg = Registry::new(dir.path.clone(), &["bash".into()]);

        // success: exit code, stdout captured; cwd is the workspace root
        let o = reg
            .run("bash", &json!({"command":"echo hello && cat marker.txt"}))
            .await;
        assert!(o.ok, "{}", o.output);
        assert!(
            o.output.contains("exit code: 0")
                && o.output.contains("hello")
                && o.output.contains('m'),
            "{}",
            o.output
        );

        // non-zero exit is reported with stderr and marked failed
        let o = reg
            .run("bash", &json!({"command":"echo boom >&2; exit 3"}))
            .await;
        assert!(!o.ok, "{}", o.output);
        assert!(
            o.output.contains("exit code: 3") && o.output.contains("boom"),
            "{}",
            o.output
        );

        // missing argument → clean error
        let o = reg.run("bash", &json!({})).await;
        assert!(!o.ok && o.output.contains("command"), "{}", o.output);
    }

    #[tokio::test]
    async fn bash_timeout_kills_and_allowlist_enforced() {
        let dir = tmpdir("sh2");
        let reg = Registry::new(dir.path.clone(), &["bash".into()]);

        // timeout kills the child well before `sleep 5` finishes
        let t0 = std::time::Instant::now();
        let o = reg
            .run("bash", &json!({"command":"sleep 5","timeout":1}))
            .await;
        assert!(
            t0.elapsed().as_secs() < 4,
            "timeout did not kill the process"
        );
        assert!(!o.ok && o.output.contains("timed out"), "{}", o.output);

        // a tool that exists but is not in allow_tools is refused at dispatch
        let reg2 = Registry::new(dir.path.clone(), &["read".into()]);
        let o = reg2.run("bash", &json!({"command":"echo hi"})).await;
        assert!(!o.ok && o.output.contains("not enabled"), "{}", o.output);
    }
}

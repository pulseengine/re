//! Minimal Model Context Protocol client over stdio (JSON-RPC 2.0, Content-Length framing).
//!
//! Speaks just enough of the spec for tool use: `initialize` → `notifications/initialized`
//! → `tools/list`, then `tools/call` on demand. One reader task demultiplexes responses by
//! request id; if the child process dies the client marks itself down and calls fail fast.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::{Mutex, OnceCell, mpsc, oneshot};

pub const PROTOCOL_VERSION: &str = "2025-06-18";
const INIT_TIMEOUT: Duration = Duration::from_secs(10);
const CALL_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
pub struct McpTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

struct Inner {
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>,
    next_id: AtomicU64,
    alive: AtomicBool,
}

pub struct McpServer {
    name: String,
    inner: Arc<Inner>,
    tx: mpsc::UnboundedSender<Vec<u8>>,
    tools: OnceCell<Vec<McpTool>>,
}

impl McpServer {
    pub fn is_alive(&self) -> bool {
        self.inner.alive.load(Ordering::Relaxed)
    }
    /// Tools discovered at connect time (empty until/ unless `tools/list` succeeded).
    pub fn tools(&self) -> Vec<McpTool> {
        self.tools.get().cloned().unwrap_or_default()
    }

    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        if !self.is_alive() {
            bail!("mcp server `{}` is down", self.name);
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let frame = encode_frame(
            &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
        );
        let (tx, rx) = oneshot::channel();
        self.inner.pending.lock().await.insert(id, tx);
        if self.tx.send(frame).is_err() {
            self.inner.pending.lock().await.remove(&id);
            bail!("mcp server `{}` stdin is closed", self.name);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(v))) => Ok(v),
            Ok(Ok(Err(msg))) => bail!("mcp server `{}`: {msg}", self.name),
            Ok(Err(_)) => bail!(
                "mcp server `{}` went away while handling `{method}`",
                self.name
            ),
            Err(_) => {
                self.inner.pending.lock().await.remove(&id);
                bail!(
                    "mcp server `{}` timed out ({timeout:?}) on `{method}`",
                    self.name
                )
            }
        }
    }

    pub async fn call_tool(&self, tool: &str, args: &Value) -> Result<String> {
        let res = self
            .request(
                "tools/call",
                json!({ "name": tool, "arguments": args }),
                CALL_TIMEOUT,
            )
            .await?;
        // result shape: {"content":[{"type":"text","text":"..."}, ...], "isError"?: bool}
        let mut out = String::new();
        for part in res
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            match part.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(t) = part.get("text").and_then(Value::as_str) {
                        if !out.is_empty() {
                            out.push('\n');
                        }
                        out.push_str(t);
                    }
                }
                Some(other) => out.push_str(&format!("[unsupported mcp content type: {other}]")),
                None => {}
            }
        }
        if res.get("isError").and_then(Value::as_bool).unwrap_or(false) {
            bail!("tool `{tool}` returned an error: {}", first_line(&out));
        }
        Ok(if out.is_empty() {
            "(no output)".into()
        } else {
            out
        })
    }
}

/// Connect, handshake and list tools. Returns a ready client; `tools()` is populated.
pub async fn connect(cfg: &crate::config::McpServer) -> Result<Arc<McpServer>> {
    let mut cmd = Command::new(&cfg.command);
    cmd.args(&cfg.args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (k, v) in &cfg.env {
        cmd.env(k, v);
    }
    if !cfg.cwd.is_empty() {
        cmd.current_dir(&cfg.cwd);
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawning mcp server `{}`", cfg.command))?;
    // cloned for the spawned tasks (they need 'static, `cfg` is a borrowed param)
    let server_name = cfg.name.clone();

    let stdin = child.stdin.take().context("stdin of mcp child")?;
    let stdout = child.stdout.take().context("stdout of mcp child")?;
    if let Some(stderr) = child.stderr.take() {
        // drain stderr to logs so a chatty server cannot block on a full pipe
        let name = server_name.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let mut lines = tokio::io::BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::debug!(server = %name, "[mcp stderr] {line}");
            }
        });
    }

    let inner = Arc::new(Inner {
        pending: Mutex::new(HashMap::new()),
        next_id: AtomicU64::new(0),
        alive: AtomicBool::new(true),
    });
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();

    // writer task
    {
        let inner = inner.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let mut stdin = stdin;
            while let Some(bytes) = rx.recv().await {
                if stdin.write_all(&bytes).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
            inner.alive.store(false, Ordering::Relaxed);
        });
    }

    // reader task
    {
        let inner = inner.clone();
        let name = server_name.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut stdout = stdout; // ChildStdout: AsyncRead + Unpin
            let mut dec = FrameDecoder::new();
            let mut buf = vec![0u8; 65536];
            loop {
                match stdout.read(&mut buf).await {
                    Ok(0) => break, // EOF → server exited
                    Ok(n) => {
                        if let Ok(frames) = dec.push(&buf[..n]) {
                            for msg in frames {
                                dispatch(inner.clone(), msg).await;
                            }
                        } else {
                            tracing::warn!(server = %name, "[mcp] malformed frame; closing stream");
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            inner.alive.store(false, Ordering::Relaxed);
        });
    }

    // status task: mark down when the child exits
    {
        let inner = inner.clone();
        tokio::spawn(async move {
            let _ = child.wait().await;
            inner.alive.store(false, Ordering::Relaxed);
        });
    }

    let server = Arc::new(McpServer {
        name: cfg.name.clone(),
        inner,
        tx,
        tools: OnceCell::new(),
    });

    // handshake: initialize → notifications/initialized → tools/list
    let init_params = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": {},
        "clientInfo": { "name": "re", "version": env!("CARGO_PKG_VERSION") },
    });
    match server
        .request("initialize", init_params, INIT_TIMEOUT)
        .await
    {
        Ok(_) => {}
        Err(e) => bail!("mcp initialize failed for `{}`: {e:#}", cfg.name),
    }
    // notification (no response expected)
    let _ = server.tx.send(encode_frame(
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    ));

    if let Ok(res) = server.request("tools/list", json!({}), INIT_TIMEOUT).await {
        let tools: Vec<McpTool> = res
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|t| {
                Some(McpTool {
                    name: t.get("name").and_then(Value::as_str)?.to_string(),
                    description: t
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    input_schema: t
                        .get("inputSchema")
                        .cloned()
                        .filter(|s| s.is_object())
                        .unwrap_or_else(|| json!({"type":"object"})),
                })
            })
            .collect();
        let _ = server.tools.set(tools.clone());
        tracing::info!(server = %cfg.name, tools = tools.len(), "mcp connected");
    } else {
        tracing::warn!(server = %cfg.name, "tools/list failed; no mcp tools registered");
    }

    Ok(server)
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").chars().take(120).collect()
}

async fn dispatch(inner: Arc<Inner>, msg: Value) {
    let Some(id) = msg.get("id").and_then(Value::as_u64) else {
        // server notification — nothing to act on in v1
        tracing::trace!(?msg, "[mcp] notification");
        return;
    };
    let res = if let Some(err) = msg.get("error") {
        Err(format!("jsonrpc error: {err}"))
    } else {
        Ok(msg.get("result").cloned().unwrap_or(Value::Null))
    };
    {
        let mut pending = inner.pending.lock().await;
        if let Some(tx) = pending.remove(&id) {
            let _ = tx.send(res);
        }
    }
}

// ---- Content-Length framing codec -------------------------------------------

pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Feed raw bytes; returns all complete JSON messages decoded so far.
    pub fn push(&mut self, data: &[u8]) -> Result<Vec<Value>> {
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();
        loop {
            // find header terminator (CRLF preferred, bare LF tolerated)
            let Some((hdr_end, sep_len)) = find_terminator(&self.buf) else {
                break;
            };
            let header = std::str::from_utf8(&self.buf[..hdr_end]).context("non-utf8 headers")?;
            let mut content_length: Option<usize> = None;
            for line in header.lines() {
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_length = v.trim().parse().ok();
                }
            }
            let Some(n) = content_length else {
                bail!("missing Content-Length header")
            };
            let body_start = hdr_end + sep_len;
            if self.buf.len() < body_start + n {
                break; // wait for more bytes
            }
            let body = self.buf[body_start..body_start + n].to_vec();
            self.buf.drain(..body_start + n);
            out.push(serde_json::from_slice(&body).with_context(|| "invalid JSON frame")?);
        }
        // guard against unbounded growth on a misbehaving server (no complete header)
        if self.buf.len() > 16 * 1024 * 1024 {
            bail!("frame buffer exceeded 16 MB without a complete frame");
        }
        Ok(out)
    }
}

fn find_terminator(buf: &[u8]) -> Option<(usize, usize)> {
    // returns (header_end_offset, separator_len)
    if let Some(i) = memmem(buf, b"\r\n\r\n") {
        return Some((i, 4));
    }
    if let Some(i) = memmem(buf, b"\n\n") {
        return Some((i, 2));
    }
    None
}

/// Tiny dependency-free substring search.
fn memmem(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.len() > hay.len() {
        return None;
    }
    (0..=hay.len() - needle.len()).find(|&i| &hay[i..i + needle.len()] == needle)
}

/// Encode a JSON-RPC message with Content-Length framing.
pub fn encode_frame(msg: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(msg).expect("serialize frame");
    let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    out.extend_from_slice(&body);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(s: &str) -> Vec<u8> {
        encode_frame(&Value::String(s.into()))
    }

    #[test]
    fn decodes_single_complete_frame() {
        let mut d = FrameDecoder::new();
        let msgs = d.push(&frame("hello")).unwrap();
        assert_eq!(msgs, vec![Value::String("hello".into())]);
        assert!(d.buf.is_empty());
    }

    #[test]
    fn decodes_frame_split_across_reads() {
        let f = frame("split me across three reads");
        let mut d = FrameDecoder::new();
        let a = f.len() / 3;
        assert!(d.push(&f[..a]).unwrap().is_empty());
        assert!(d.push(&f[a..2 * a]).unwrap().is_empty());
        let msgs = d.push(&f[2 * a..]).unwrap();
        assert_eq!(
            msgs,
            vec![Value::String("split me across three reads".into())]
        );
    }

    #[test]
    fn decodes_two_frames_in_one_read() {
        let mut f1 = frame("one");
        let f2 = frame("two");
        f1.extend_from_slice(&f2);
        let msgs = FrameDecoder::new().push(&f1).unwrap();
        assert_eq!(
            msgs,
            vec![Value::String("one".into()), Value::String("two".into())]
        );
    }

    #[test]
    fn tolerates_bare_lf_separator() {
        let body = br#"{"a":1}"#;
        let mut raw = format!("Content-Length: {}\n\n", body.len()).into_bytes();
        raw.extend_from_slice(body);
        let msgs = FrameDecoder::new().push(&raw).unwrap();
        assert_eq!(msgs, vec![json!({"a": 1})]);
    }

    #[test]
    fn rejects_missing_content_length() {
        let mut d = FrameDecoder::new();
        assert!(d.push(b"X-Foo: 1\r\n\r\n{}").is_err());
    }

    #[test]
    fn encode_frame_roundtrip() {
        let v = json!({"jsonrpc": "2.0", "id": 7, "method": "ping"});
        let raw = encode_frame(&v);
        assert!(raw.starts_with(b"Content-Length: "));
        let msgs = FrameDecoder::new().push(&raw).unwrap();
        assert_eq!(msgs, vec![v]);
    }

    #[test]
    fn memmem_basic() {
        assert_eq!(memmem(b"abc\r\n\r\ndef", b"\r\n\r\n"), Some(3));
        assert_eq!(memmem(b"nope", b"\r\n\r\n"), None);
    }
}

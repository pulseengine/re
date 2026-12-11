//! The model relay a confined worker talks to.
//!
//! A worker runs inside zwinger with no network except one loopback port. This relay listens
//! there, outside the sandbox, and forwards exactly one kind of request: `POST` to the chat
//! path, with a JSON object body, carrying the relay's own secret as its bearer token.
//!
//! - **Who may use it:** the port is reachable by every local process, so each relay makes a
//!   random secret and refuses any request without it. Only the worker it was started for gets
//!   the secret.
//! - **What reaches the model server:** the worker's headers are dropped and the provider token
//!   is added here, so the token never enters the sandbox. The upstream URL and the model are
//!   fixed when the relay starts: the body's `model` is overwritten and `n` removed. At most
//!   `max_requests` requests are forwarded.
//! - **What comes back:** the response streams back (status, content type, body), one request
//!   per connection. An upstream failure is a generic 502; its detail goes to the parent's log.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// The only path the relay forwards; `re exec`'s default chat path.
pub const CHAT_PATH: &str = "/v1/chat/completions";

/// Largest request body accepted from a worker.
const MAX_BODY: usize = 8 * 1024 * 1024;

/// Largest request head accepted from a worker.
const MAX_HEAD: usize = 16 * 1024;

/// How long a worker may take to send its whole request.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Where the relay forwards to, and what it allows.
#[derive(Clone)]
pub struct Upstream {
    /// The full chat URL.
    pub url: String,
    /// The provider token; empty for none.
    pub token: String,
    /// The model every forwarded request uses, whatever the worker asked for.
    pub model: String,
    /// The most requests this relay forwards.
    pub max_requests: u64,
}

struct Shared {
    up: Upstream,
    secret: String,
    client: reqwest::Client,
    forwarded: AtomicU64,
    refused: AtomicU64,
}

/// A running relay. Dropping it stops accepting connections.
pub struct Relay {
    pub port: u16,
    shared: Arc<Shared>,
    task: tokio::task::JoinHandle<()>,
}

impl Relay {
    /// The bearer token the worker must send; give it to that worker only.
    pub fn secret(&self) -> &str {
        &self.shared.secret
    }

    /// Requests forwarded to the model server so far.
    pub fn forwarded(&self) -> u64 {
        self.shared.forwarded.load(Ordering::Relaxed)
    }

    /// Requests refused (no secret, wrong method or path, bad body, over the limit) so far.
    pub fn refused(&self) -> u64 {
        self.shared.refused.load(Ordering::Relaxed)
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Start a relay on an unused 127.0.0.1 port.
pub async fn start(upstream: Upstream) -> Result<Relay> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("relay: bind 127.0.0.1")?;
    let port = listener.local_addr()?.port();
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .build()
        .context("relay: http client")?;
    let shared = Arc::new(Shared {
        up: upstream,
        secret: random_secret()?,
        client,
        forwarded: AtomicU64::new(0),
        refused: AtomicU64::new(0),
    });
    let s = shared.clone();
    let task = tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let s = s.clone();
            tokio::spawn(async move { serve(sock, &s).await });
        }
    });
    Ok(Relay { port, shared, task })
}

/// 32 hex characters from the OS's random source.
fn random_secret() -> Result<String> {
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes))
        .context("relay: read /dev/urandom")?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Equal without an early exit, so the comparison time does not tell how much matched.
fn same_secret(given: &str, secret: &str) -> bool {
    let (a, b) = (given.as_bytes(), secret.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn serve(mut sock: TcpStream, s: &Shared) {
    let body = match admit(&mut sock, s).await {
        Ok(body) => body,
        Err((status, text)) => {
            s.refused.fetch_add(1, Ordering::Relaxed);
            let _ = reply(&mut sock, status, text).await;
            return;
        }
    };
    let mut req = s
        .client
        .post(&s.up.url)
        .header("content-type", "application/json")
        .body(body);
    if !s.up.token.is_empty() {
        req = req.bearer_auth(&s.up.token);
    }
    match req.send().await {
        Ok(resp) => {
            let _ = stream_back(&mut sock, resp).await;
        }
        Err(e) => {
            tracing::warn!(error = %e.without_url(), "worker relay: upstream request failed");
            let _ = reply(&mut sock, 502, "relay: upstream unavailable\n").await;
        }
    }
}

/// The body to forward, or the status and text to refuse the request with.
async fn admit(sock: &mut TcpStream, s: &Shared) -> Result<Vec<u8>, (u16, &'static str)> {
    let req = match tokio::time::timeout(READ_TIMEOUT, read_request(sock)).await {
        Ok(Ok(req)) => req,
        Ok(Err(status)) => return Err((status, "refused by the worker relay\n")),
        Err(_) => return Err((408, "request too slow\n")),
    };
    let given = req.auth.as_deref().and_then(|a| a.strip_prefix("Bearer "));
    if !given.is_some_and(|g| same_secret(g, &s.secret)) {
        return Err((401, "relay: no or wrong secret\n"));
    }
    let body = policy(&req.body, &s.up.model).ok_or((400, "relay: body is not a JSON object\n"))?;
    if !take_slot(&s.forwarded, s.up.max_requests) {
        return Err((429, "relay: request limit reached\n"));
    }
    Ok(body)
}

/// Count one request against `max`; false once `max` were counted. A plain
/// compare-exchange loop: `try_update` needs Rust 1.95, `fetch_update` is deprecated.
fn take_slot(count: &AtomicU64, max: u64) -> bool {
    let mut n = count.load(Ordering::Relaxed);
    while n < max {
        match count.compare_exchange_weak(n, n + 1, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(seen) => n = seen,
        }
    }
    false
}

/// The body with `model` set to the relay's model and `n` removed; `None` if not a JSON object.
fn policy(body: &[u8], model: &str) -> Option<Vec<u8>> {
    let mut v: serde_json::Value = serde_json::from_slice(body).ok()?;
    let obj = v.as_object_mut()?;
    obj.insert("model".into(), serde_json::Value::String(model.to_string()));
    obj.remove("n");
    serde_json::to_vec(&v).ok()
}

/// What the relay reads from a worker's request.
pub(crate) struct Request {
    pub auth: Option<String>,
    pub body: Vec<u8>,
}

/// A `POST CHAT_PATH` request, or the status to refuse it with.
pub(crate) async fn read_request<R: AsyncReadExt + Unpin>(sock: &mut R) -> Result<Request, u16> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let split = loop {
        let n = sock.read(&mut chunk).await.map_err(|_| 400u16)?;
        if n == 0 {
            return Err(400);
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buf.len() > MAX_HEAD {
            return Err(431);
        }
    };
    let head = std::str::from_utf8(&buf[..split]).map_err(|_| 400u16)?;
    let (len, auth) = check_head(head)?;
    let mut body = buf[split + 4..].to_vec();
    while body.len() < len {
        let n = sock.read(&mut chunk).await.map_err(|_| 400u16)?;
        if n == 0 {
            return Err(400);
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(len);
    Ok(Request { auth, body })
}

/// The content length and Authorization value of an acceptable request head, or the status to
/// refuse it with.
fn check_head(head: &str) -> Result<(usize, Option<String>), u16> {
    let mut lines = head.split("\r\n");
    let mut parts = lines.next().unwrap_or_default().split(' ');
    let (method, path) = (
        parts.next().unwrap_or_default(),
        parts.next().unwrap_or_default(),
    );
    if method != "POST" {
        return Err(405);
    }
    if path != CHAT_PATH {
        return Err(404);
    }
    let (mut len, mut auth) = (None, None);
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Err(400);
        };
        match name.trim().to_ascii_lowercase().as_str() {
            "transfer-encoding" => return Err(411), // only a known length is relayed
            "content-length" if len.is_some() => return Err(400),
            "content-length" => len = Some(value.trim().parse::<usize>().map_err(|_| 400u16)?),
            "authorization" if auth.is_some() => return Err(400),
            "authorization" => auth = Some(value.trim().to_string()),
            _ => {}
        }
    }
    match len {
        Some(n) if n <= MAX_BODY => Ok((n, auth)),
        Some(_) => Err(413),
        None => Err(411),
    }
}

async fn stream_back(sock: &mut TcpStream, resp: reqwest::Response) -> std::io::Result<()> {
    let status = resp.status();
    let ctype = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .filter(|v| v.bytes().all(|b| (0x20..0x7f).contains(&b)))
        .unwrap_or("application/octet-stream")
        .to_string();
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {ctype}\r\nConnection: close\r\n\r\n",
        status.as_u16(),
        status.canonical_reason().unwrap_or("Status")
    );
    sock.write_all(head.as_bytes()).await?;
    let mut body = resp.bytes_stream();
    while let Some(chunk) = body.next().await {
        match chunk {
            Ok(bytes) => sock.write_all(&bytes).await?,
            Err(_) => break,
        }
    }
    sock.shutdown().await
}

async fn reply(sock: &mut TcpStream, status: u16, text: &str) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} Relay\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
    sock.write_all(head.as_bytes()).await?;
    sock.shutdown().await
}

#[cfg(test)]
#[path = "relay_tests.rs"]
mod tests;

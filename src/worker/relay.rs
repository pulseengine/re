//! The model relay a confined worker talks to.
//!
//! A worker runs inside zwinger with no network except one loopback port. This relay listens
//! there, outside the sandbox, and forwards exactly one kind of request: `POST` to the chat
//! path, with a JSON body. Nothing the worker sends besides that body reaches the model server:
//! its headers are dropped, the token is added here, and the upstream URL is fixed when the
//! relay starts. So the token never enters the sandbox, and the worker cannot use the relay to
//! reach any other URL. The response streams back unchanged (status, content type, body), one
//! request per connection.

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

/// Where the relay forwards to: the full chat URL and the token (empty for none).
#[derive(Clone)]
pub struct Upstream {
    pub url: String,
    pub token: String,
}

/// A running relay. Dropping it stops accepting connections.
pub struct Relay {
    pub port: u16,
    forwarded: Arc<AtomicU64>,
    refused: Arc<AtomicU64>,
    task: tokio::task::JoinHandle<()>,
}

impl Relay {
    /// Requests forwarded to the model server so far.
    pub fn forwarded(&self) -> u64 {
        self.forwarded.load(Ordering::Relaxed)
    }

    /// Requests refused (wrong method or path, too large, malformed) so far.
    pub fn refused(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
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
    let forwarded = Arc::new(AtomicU64::new(0));
    let refused = Arc::new(AtomicU64::new(0));
    let (f, r) = (forwarded.clone(), refused.clone());
    let task = tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let (client, upstream, f, r) = (client.clone(), upstream.clone(), f.clone(), r.clone());
            tokio::spawn(async move {
                let counter = match serve(sock, &client, &upstream).await {
                    Served::Forwarded => f,
                    Served::Refused => r,
                };
                counter.fetch_add(1, Ordering::Relaxed);
            });
        }
    });
    Ok(Relay {
        port,
        forwarded,
        refused,
        task,
    })
}

enum Served {
    Forwarded,
    Refused,
}

async fn serve(mut sock: TcpStream, client: &reqwest::Client, up: &Upstream) -> Served {
    let body = match tokio::time::timeout(READ_TIMEOUT, read_request(&mut sock)).await {
        Ok(Ok(body)) => body,
        Ok(Err(status)) => {
            let _ = reply(&mut sock, status, "refused by the worker relay\n").await;
            return Served::Refused;
        }
        Err(_) => {
            let _ = reply(&mut sock, 408, "request too slow\n").await;
            return Served::Refused;
        }
    };
    let mut req = client
        .post(&up.url)
        .header("content-type", "application/json")
        .body(body);
    if !up.token.is_empty() {
        req = req.bearer_auth(&up.token);
    }
    match req.send().await {
        Ok(resp) => {
            let _ = stream_back(&mut sock, resp).await;
        }
        Err(e) => {
            // The upstream URL is the operator's own; the error text carries no token.
            let _ = reply(&mut sock, 502, &format!("relay: {e}\n")).await;
        }
    }
    Served::Forwarded
}

/// The body of a `POST CHAT_PATH` request, or the status to refuse it with.
pub(crate) async fn read_request<R: AsyncReadExt + Unpin>(sock: &mut R) -> Result<Vec<u8>, u16> {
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
    let len = check_head(head)?;
    let mut body = buf[split + 4..].to_vec();
    while body.len() < len {
        let n = sock.read(&mut chunk).await.map_err(|_| 400u16)?;
        if n == 0 {
            return Err(400);
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(len);
    Ok(body)
}

/// The content length of an acceptable request head, or the status to refuse it with.
fn check_head(head: &str) -> Result<usize, u16> {
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split(' ');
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
    let mut len = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Err(400);
        };
        let name = name.trim().to_ascii_lowercase();
        if name == "transfer-encoding" {
            return Err(411); // only a known length is relayed
        }
        if name == "content-length" {
            if len.is_some() {
                return Err(400);
            }
            len = Some(value.trim().parse::<usize>().map_err(|_| 400u16)?);
        }
    }
    match len {
        Some(n) if n <= MAX_BODY => Ok(n),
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

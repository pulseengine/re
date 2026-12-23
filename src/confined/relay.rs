//! What a confined session can ask the model server: which models there are, and a chat answer.
//!
//! The server runs outside the sandbox and may offer more, such as loading or downloading
//! models or calling tools. So the session never gets its port. It gets this relay's, which
//! passes on the requests in [`ALLOWED`] and answers 403 to every other one. A chat request must
//! have the shape re itself sends ([`shape`]): text only, so no address the server would fetch,
//! and no tool the server would run.
//!
//! One request per connection, HTTP/1.1, with a Content-Length: what re itself sends. The answer
//! is chunked, and without its last chunk when the server broke off: re must not take half an
//! answer for a whole one.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

use crate::worker::shape;

const ALLOWED: &[(&str, &str)] = &[
    ("GET", "/api/v1/models"),
    ("GET", "/v1/models"),
    ("POST", "/v1/chat/completions"),
];
const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 64 * 1024 * 1024;
const MAX_CONNECTIONS: usize = 16;
/// For the whole request to arrive; an answer may take as long as the model needs.
const ARRIVE: Duration = Duration::from_secs(30);

/// Serve until dropped. `server` is the model server's `http://host:port`.
pub async fn serve(listener: TcpListener, server: String) {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .expect("reqwest client");
    let free = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    loop {
        let permit = free.clone().acquire_owned().await;
        let Ok((sock, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let (client, server) = (client.clone(), server.clone());
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(e) = answer(sock, &client, &server).await {
                tracing::debug!("relay: {e:#}");
            }
        });
    }
}

struct Request {
    method: String,
    path: String,
    body: Vec<u8>,
}

async fn answer(mut sock: TcpStream, client: &reqwest::Client, server: &str) -> Result<()> {
    let req = match timeout(ARRIVE, read(&mut sock)).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return refuse(&mut sock, "400 Bad Request", &format!("{e}")).await,
        Err(_) => return refuse(&mut sock, "408 Request Timeout", "too slow").await,
    };
    let Some((method, path)) = ALLOWED
        .iter()
        .find(|(m, p)| *m == req.method && *p == req.path)
    else {
        let why = "a confined session may only list models and chat";
        return refuse(&mut sock, "403 Forbidden", why).await;
    };
    let url = format!("{server}{path}");
    let up = if *method == "GET" {
        client.get(url)
    } else {
        match chat(&req.body) {
            Ok(body) => client
                .post(url)
                .header("content-type", "application/json")
                .body(body),
            Err(why) => return refuse(&mut sock, "403 Forbidden", &why).await,
        }
    };
    let resp = tokio::select! {
        r = up.send() => match r {
            Ok(r) => r,
            Err(_) => {
                return refuse(&mut sock, "502 Bad Gateway", "the model server did not answer").await;
            }
        },
        () = gone(&mut sock) => return Ok(()),
    };
    pass(resp, sock).await
}

/// Hand the server's answer on as it comes.
async fn pass(mut resp: reqwest::Response, mut sock: TcpStream) -> Result<()> {
    let kind = resp.headers().get("content-type");
    let kind = kind.and_then(|v| v.to_str().ok()).unwrap_or("text/plain");
    let head = format!(
        "HTTP/1.1 {}\r\nContent-Type: {kind}\r\nTransfer-Encoding: chunked\r\n\
         Connection: close\r\n\r\n",
        resp.status()
    );
    sock.write_all(head.as_bytes()).await?;
    // Dropping the upstream answer when the session hangs up stops the model's work.
    loop {
        let part = tokio::select! {
            p = resp.chunk() => p?,
            () = gone(&mut sock) => return Ok(()),
        };
        match part {
            Some(bytes) if bytes.is_empty() => {}
            Some(bytes) => {
                let size = format!("{:x}\r\n", bytes.len());
                sock.write_all(size.as_bytes()).await?;
                sock.write_all(&bytes).await?;
                sock.write_all(b"\r\n").await?;
            }
            None => {
                sock.write_all(b"0\r\n\r\n").await?;
                return Ok(sock.shutdown().await?);
            }
        }
    }
}

/// The chat request to send on, written anew from what was understood of `body`.
fn chat(body: &[u8]) -> std::result::Result<Vec<u8>, String> {
    let v: serde_json::Value = serde_json::from_slice(body).map_err(|_| "not JSON")?;
    let obj = v.as_object().ok_or("not a JSON object")?;
    shape::check(obj)?;
    if !obj.get("model").is_some_and(|m| m.is_string()) {
        return Err("a request without a model".into());
    }
    Ok(v.to_string().into_bytes())
}

/// Returns when the session has closed its end; anything more it sends is dropped.
async fn gone(sock: &mut TcpStream) {
    let mut b = [0u8; 256];
    while matches!(sock.read(&mut b).await, Ok(1..)) {}
}

async fn refuse(sock: &mut TcpStream, status: &str, why: &str) -> Result<()> {
    let text = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{why}",
        why.len()
    );
    sock.write_all(text.as_bytes()).await?;
    Ok(sock.shutdown().await?)
}

async fn read(sock: &mut TcpStream) -> Result<Request> {
    let (mut buf, mut chunk) = (Vec::new(), vec![0u8; 16 * 1024]);
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buf.len() > MAX_HEAD {
            bail!("the head is too long");
        }
        match sock.read(&mut chunk).await? {
            0 => bail!("the request ended early"),
            n => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let (method, path, len) = head(std::str::from_utf8(&buf[..end])?)?;
    let mut body = buf.split_off(end + 4);
    while body.len() < len {
        match sock.read(&mut chunk).await? {
            0 => bail!("the request ended early"),
            n => body.extend_from_slice(&chunk[..n]),
        }
    }
    if body.len() > len {
        bail!("more than one request");
    }
    Ok(Request { method, path, body })
}

/// Method, path and body length from the head's text.
fn head(text: &str) -> Result<(String, String, usize)> {
    let mut lines = text.split("\r\n");
    let first: Vec<&str> = lines.next().unwrap_or_default().split(' ').collect();
    let [method, path, "HTTP/1.1"] = first[..] else {
        bail!("not an HTTP/1.1 request");
    };
    let mut len = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            bail!("a header without a colon");
        };
        if name.eq_ignore_ascii_case("transfer-encoding") {
            bail!("a body needs a Content-Length");
        }
        if name.eq_ignore_ascii_case("content-length") {
            let n: usize = value.trim().parse()?;
            if n > MAX_BODY || len.is_some() {
                bail!("a wrong Content-Length");
            }
            len = Some(n);
        }
    }
    Ok((method.into(), path.into(), len.unwrap_or(0)))
}

#[cfg(test)]
#[path = "relay_tests.rs"]
mod tests;

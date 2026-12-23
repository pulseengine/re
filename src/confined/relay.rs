//! What a confined session can ask the model server: which models there are, and a chat answer.
//!
//! The server runs outside the sandbox and may offer more, such as loading or downloading
//! models or calling tools. So the session never gets its port. It gets this relay's, which
//! passes on the requests in [`ALLOWED`] and answers 403 to every other one. A chat request must
//! have the shape re itself sends ([`shape`]): text only, so no address the server would fetch,
//! and no tool the server would run.
//!
//! With a hosted model ([`Hosted`]) the session must show its password, and the relay itself
//! answers which models there are: the one.
//!
//! One request per connection, HTTP/1.1, with a Content-Length: what re itself sends. The answer
//! is chunked, and without its last chunk when the server broke off: re must not take half an
//! answer for a whole one.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

use super::hosted::{Held, Hosted};
use crate::worker::shape;

const ALLOWED: &[(&str, &str)] = &[
    ("GET", "/api/v1/models"),
    ("GET", "/v1/models"),
    ("POST", "/v1/chat/completions"),
];
const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 64 * 1024 * 1024;
/// Of a provider's error text.
const MAX_ERROR: usize = 64 * 1024;
const MAX_CONNECTIONS: usize = 16;
/// For the whole request to arrive; an answer may take as long as the model needs.
const ARRIVE: Duration = Duration::from_secs(30);

/// Who answers.
#[derive(Clone)]
pub enum Upstream {
    /// The model server on this machine, as `http://host:port`.
    Local(String),
    Hosted(Arc<Hosted>),
}

/// Serve until dropped.
pub async fn serve(listener: TcpListener, up: Upstream) {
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
        let (client, up) = (client.clone(), up.clone());
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(e) = answer(sock, &client, &up).await {
                tracing::debug!("relay: {e:#}");
            }
        });
    }
}

struct Request {
    method: String,
    path: String,
    /// The `Authorization` header.
    auth: String,
    body: Vec<u8>,
}

async fn answer(mut sock: TcpStream, client: &reqwest::Client, up: &Upstream) -> Result<()> {
    let req = match timeout(ARRIVE, read(&mut sock)).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return refuse(&mut sock, "400 Bad Request", &format!("{e}")).await,
        Err(_) => return refuse(&mut sock, "408 Request Timeout", "too slow").await,
    };
    if let Upstream::Hosted(h) = up {
        if req.auth != format!("Bearer {}", h.password) {
            return refuse(&mut sock, "401 Unauthorized", "not this session").await;
        }
    }
    let Some((method, path)) = ALLOWED
        .iter()
        .find(|(m, p)| *m == req.method && *p == req.path)
    else {
        let why = "a confined session may only list models and chat";
        return refuse(&mut sock, "403 Forbidden", why).await;
    };
    let (send, held) = match (up, *method) {
        (Upstream::Local(server), "GET") => (client.get(format!("{server}{path}")), None),
        (Upstream::Hosted(h), "GET") => {
            return reply(&mut sock, "200 OK", "application/json", &models(h, path)).await;
        }
        _ => match chat(&req.body).and_then(|body| request(client, up, path, body)) {
            Ok(r) => r,
            Err((status, why)) => return refuse(&mut sock, status, &why).await,
        },
    };
    let resp = tokio::select! {
        r = send.send() => match r {
            Ok(r) => r,
            Err(e) => {
                if let Some(held) = held.filter(|_| e.is_connect()) {
                    held.free();
                }
                return refuse(&mut sock, "502 Bad Gateway", "the model server did not answer").await;
            }
        },
        () = gone(&mut sock) => return Ok(()),
    };
    match up {
        Upstream::Hosted(h) if !resp.status().is_success() => {
            if let Some(held) = held.filter(|_| UNBILLED.contains(&resp.status().as_u16())) {
                held.free();
            }
            failed(h, resp, sock).await
        }
        _ => pass(resp, sock, held).await,
    }
}

/// The provider refused before any work: the key, the credit, the rate.
const UNBILLED: &[u16] = &[401, 402, 429];

/// A status and a reason for the session.
type Refusal = (&'static str, String);

/// The chat request to send, and for a hosted model what is held for its cost.
fn request(
    client: &reqwest::Client,
    up: &Upstream,
    path: &str,
    body: Map<String, Value>,
) -> std::result::Result<(reqwest::RequestBuilder, Option<Held>), Refusal> {
    match up {
        Upstream::Local(server) => {
            let r = client.post(format!("{server}{path}"));
            Ok((r.json(&Value::Object(body)), None))
        }
        Upstream::Hosted(h) => {
            let held = h.take(body).map_err(|why| ("402 Payment Required", why))?;
            let r = client.post(&h.url).bearer_auth(&h.key).json(&held.body);
            Ok((r, Some(held)))
        }
    }
}

/// The one hosted model, in the form each of the two lists has.
fn models(h: &Hosted, path: &str) -> String {
    let id = &h.model;
    let list = if path == "/v1/models" {
        json!({ "data": [{ "id": id }] })
    } else {
        let loaded = json!([{ "id": id, "config": { "context_length": h.context_tokens } }]);
        json!({ "models": [{ "key": id, "type": "llm", "loaded_instances": loaded }] })
    };
    list.to_string()
}

/// Hand on the provider's error, without the key should it be in there.
async fn failed(h: &Hosted, mut resp: reqwest::Response, mut sock: TcpStream) -> Result<()> {
    let mut text = Vec::new();
    let all = async {
        while text.len() < MAX_ERROR {
            let Ok(Some(part)) = resp.chunk().await else {
                break;
            };
            text.extend_from_slice(&part);
        }
    };
    let _ = timeout(ARRIVE, all).await;
    let text = h.clean(&String::from_utf8_lossy(&text));
    refuse(&mut sock, &resp.status().to_string(), &text).await
}

/// Hand the server's answer on as it comes.
async fn pass(
    mut resp: reqwest::Response,
    mut sock: TcpStream,
    mut held: Option<Held>,
) -> Result<()> {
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
            Some(bytes) => match &mut held {
                Some(h) => chunk(&mut sock, &h.read(&bytes)).await?,
                None => chunk(&mut sock, &bytes).await?,
            },
            None => {
                if let Some(h) = &mut held {
                    chunk(&mut sock, &h.complete()).await?;
                }
                sock.write_all(b"0\r\n\r\n").await?;
                return Ok(sock.shutdown().await?);
            }
        }
    }
}

async fn chunk(sock: &mut TcpStream, bytes: &[u8]) -> Result<()> {
    // An empty one would end the answer.
    if !bytes.is_empty() {
        let size = format!("{:x}\r\n", bytes.len());
        sock.write_all(size.as_bytes()).await?;
        sock.write_all(bytes).await?;
        sock.write_all(b"\r\n").await?;
    }
    Ok(())
}

/// The chat request in `body`; what is sent on is written anew from this.
fn chat(body: &[u8]) -> std::result::Result<Map<String, Value>, Refusal> {
    let no = |why: &str| ("403 Forbidden", why.to_string());
    let v: Value = serde_json::from_slice(body).map_err(|_| no("not JSON"))?;
    let Value::Object(obj) = v else {
        return Err(no("not a JSON object"));
    };
    shape::check(&obj).map_err(|why| no(&why))?;
    if !obj.get("model").is_some_and(Value::is_string) {
        return Err(no("a request without a model"));
    }
    Ok(obj)
}

/// Returns when the session has closed its end; anything more it sends is dropped.
async fn gone(sock: &mut TcpStream) {
    let mut b = [0u8; 256];
    while matches!(sock.read(&mut b).await, Ok(1..)) {}
}

async fn refuse(sock: &mut TcpStream, status: &str, why: &str) -> Result<()> {
    reply(sock, status, "text/plain", why).await
}

async fn reply(sock: &mut TcpStream, status: &str, kind: &str, body: &str) -> Result<()> {
    let text = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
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
    let head = head(std::str::from_utf8(&buf[..end])?)?;
    let mut body = buf.split_off(end + 4);
    while body.len() < head.len {
        match sock.read(&mut chunk).await? {
            0 => bail!("the request ended early"),
            n => body.extend_from_slice(&chunk[..n]),
        }
    }
    if body.len() > head.len {
        bail!("more than one request");
    }
    Ok(Request {
        method: head.method,
        path: head.path,
        auth: head.auth,
        body,
    })
}

struct Head {
    method: String,
    path: String,
    auth: String,
    /// The body's length.
    len: usize,
}

/// What matters of the head's text.
fn head(text: &str) -> Result<Head> {
    let mut lines = text.split("\r\n");
    let first: Vec<&str> = lines.next().unwrap_or_default().split(' ').collect();
    let [method, path, "HTTP/1.1"] = first[..] else {
        bail!("not an HTTP/1.1 request");
    };
    let (mut len, mut auth) = (None, String::new());
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            bail!("a header without a colon");
        };
        if name.eq_ignore_ascii_case("transfer-encoding") {
            bail!("a body needs a Content-Length");
        }
        if name.eq_ignore_ascii_case("authorization") {
            auth = value.trim().into();
        }
        if name.eq_ignore_ascii_case("content-length") {
            let n: usize = value.trim().parse()?;
            if n > MAX_BODY || len.is_some() {
                bail!("a wrong Content-Length");
            }
            len = Some(n);
        }
    }
    Ok(Head {
        method: method.into(),
        path: path.into(),
        auth,
        len: len.unwrap_or(0),
    })
}

#[cfg(test)]
#[path = "relay_tests.rs"]
mod tests;

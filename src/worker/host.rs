//! The parent's end of the model channel (`crate::channel`): the relay a confined worker
//! talks to over its stdin and stdout.
//!
//! The worker has no network and no socket. It writes chat requests as lines on stdout; this
//! host checks each one, forwards it to the provider with the provider token, and writes the
//! answer back on the worker's stdin.
//!
//! - **The token** is added here, so it never enters the sandbox.
//! - **The model and the endpoint** are fixed when the host is made. A request must name
//!   [`WORKER_MODEL`]; the host replaces it with the real model, drops `n`, and drops each
//!   field the provider does not accept (`top_k`, `reasoning_effort`, `stream_options`).
//! - **Any break of the protocol is a violation**, and the runner kills the worker for it:
//!   - a line that is not a valid message, or carries an unknown field or another version;
//!   - a line over [`MAX_REQUEST_LINE`];
//!   - a request out of order, or a second line while a request is pending;
//!   - a request for another model, or past `max_requests`;
//!   - a worker that does not read its answers.
//! - **An upstream failure** is a generic 502 to the worker; the detail goes to the parent's
//!   log only.

use std::time::Duration;

use anyhow::Result;
use futures_util::StreamExt;
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncWrite};
use tokio::time::{Instant, timeout_at};

use crate::provider::Caps;

use crate::channel::{
    self, MAX_REQUEST_LINE, MAX_RESPONSE_BODY, ParentMsg, VERSION, WorkerMsg, read_line,
};

/// The model name a worker must put in every request; the host swaps in the real one.
pub const WORKER_MODEL: &str = "relay";

/// Where the host forwards to, and what it allows.
#[derive(Clone)]
pub struct Upstream {
    /// The full chat URL.
    pub url: String,
    /// The provider token; empty for none.
    pub token: String,
    /// The model every forwarded request uses.
    pub model: String,
    /// The most requests the host forwards for one worker.
    pub max_requests: u64,
    /// How long one upstream request may take; past it the worker gets a 504.
    pub timeout: Duration,
    /// What the provider accepts: a field it does not is dropped before forwarding.
    pub caps: Caps,
}

/// How a run of [`Host::serve`] ended, when the worker kept to the protocol.
#[derive(Debug, PartialEq)]
pub enum End {
    /// The worker sent its final record.
    Final(Value),
    /// The worker closed stdout without one.
    Eof,
    /// No line within the allowed gap, or the deadline passed.
    Silent,
}

/// A break of the protocol; the worker is killed for it.
#[derive(Debug, PartialEq)]
pub struct Violation(pub String);

/// The relay for one worker.
pub struct Host {
    up: Upstream,
    client: reqwest::Client,
    next_id: u64,
    /// Requests forwarded to the provider.
    pub forwarded: u64,
    /// Requests refused as violations.
    pub refused: u64,
}

impl Host {
    pub fn new(up: Upstream) -> Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self {
            up,
            client,
            next_id: 1,
            forwarded: 0,
            refused: 0,
        })
    }

    /// Serve the worker until it sends its final record, closes stdout, stays silent for
    /// `gap` (time spent waiting on the provider does not count), or `deadline` passes.
    pub async fn serve<R, W>(
        &mut self,
        r: &mut R,
        w: &mut W,
        gap: Duration,
        deadline: Option<Instant>,
    ) -> Result<End, Violation>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        loop {
            let by = deadline.map_or(Instant::now() + gap, |d| d.min(Instant::now() + gap));
            let line = match timeout_at(by, read_line(r, MAX_REQUEST_LINE)).await {
                Err(_) => return Ok(End::Silent),
                Ok(Ok(None)) => return Ok(End::Eof),
                Ok(Ok(Some(line))) => line,
                Ok(Err(e)) => return Err(self.violation(format!("{e:#}"))),
            };
            let body = match channel::parse::<WorkerMsg>(&line) {
                Ok(WorkerMsg::Final { record, .. }) => return Ok(End::Final(record)),
                Ok(WorkerMsg::Request { id, body, .. }) => self.admit(id, body)?,
                Err(e) => return Err(self.violation(format!("{e:#}"))),
            };
            let id = self.next_id - 1;
            let (status, text) = tokio::select! {
                answer = self.forward(body) => answer,
                extra = read_line(r, MAX_REQUEST_LINE) => return self.while_pending(extra),
            };
            let msg = ParentMsg::Response {
                v: VERSION,
                id,
                status,
                body: text,
            };
            let by = Instant::now() + gap;
            match timeout_at(by, channel::write_line(w, &msg)).await {
                Ok(Ok(())) => {}
                _ => return Err(self.violation("the worker does not read its answers".into())),
            }
        }
    }

    /// A line that came while a request was pending: the end of input or the final record (a
    /// stop during a model call) end the session; anything else is a violation.
    fn while_pending(&mut self, extra: Result<Option<Vec<u8>>>) -> Result<End, Violation> {
        match extra {
            Ok(None) => Ok(End::Eof),
            Ok(Some(line)) => match channel::parse::<WorkerMsg>(&line) {
                Ok(WorkerMsg::Final { record, .. }) => Ok(End::Final(record)),
                _ => Err(self.violation("a second line while a request is pending".into())),
            },
            Err(e) => Err(self.violation(format!("{e:#}"))),
        }
    }

    /// The body to forward for request `id`, or the violation it is.
    fn admit(&mut self, id: u64, mut body: Value) -> Result<Value, Violation> {
        if id != self.next_id {
            return Err(self.violation(format!("request {id}, expected {}", self.next_id)));
        }
        let Some(obj) = body.as_object_mut() else {
            return Err(self.violation("a request body that is not a JSON object".into()));
        };
        let model = obj.get("model").and_then(Value::as_str).unwrap_or("");
        if model != WORKER_MODEL {
            return Err(self.violation(format!("a request for model {model:?}")));
        }
        if self.forwarded >= self.up.max_requests {
            return Err(self.violation(format!(
                "a request past the limit of {}",
                self.up.max_requests
            )));
        }
        if let Err(why) = check_fields(obj) {
            return Err(self.violation(why));
        }
        obj.insert("model".into(), Value::String(self.up.model.clone()));
        let asked = obj.get("max_tokens").and_then(Value::as_u64);
        let cap = asked.map_or(MAX_OUTPUT_TOKENS, |t| t.min(MAX_OUTPUT_TOKENS));
        obj.insert("max_tokens".into(), Value::from(cap));
        for (allowed, field) in [
            (self.up.caps.top_k, "top_k"),
            (self.up.caps.reasoning_effort, "reasoning_effort"),
            (self.up.caps.stream_usage, "stream_options"),
        ] {
            if !allowed {
                obj.remove(field);
            }
        }
        self.next_id += 1;
        self.forwarded += 1;
        Ok(body)
    }

    fn violation(&mut self, why: String) -> Violation {
        self.refused += 1;
        Violation(why)
    }

    /// [`Self::exchange`], bounded by the upstream timeout as a whole: headers and body.
    async fn forward(&self, body: Value) -> (u16, String) {
        match tokio::time::timeout(self.up.timeout, self.exchange(body)).await {
            Ok(answer) => answer,
            Err(_) => (504, "relay: upstream timed out".into()),
        }
    }

    /// POST `body` upstream with the provider token; the status and the whole body back.
    async fn exchange(&self, body: Value) -> (u16, String) {
        let mut req = self.client.post(&self.up.url).json(&body);
        if !self.up.token.is_empty() {
            req = req.bearer_auth(&self.up.token);
        }
        let resp = match req.send().await {
            Ok(resp) => resp,
            Err(e) => {
                tracing::warn!(error = %e.without_url(), "worker host: upstream request failed");
                return (502, "relay: upstream unavailable".into());
            }
        };
        let status = resp.status().as_u16();
        let mut stream = resp.bytes_stream();
        let mut buf = Vec::new();
        while let Some(chunk) = stream.next().await {
            let Ok(chunk) = chunk else {
                return (502, "relay: upstream response cut off".into());
            };
            if buf.len() + chunk.len() > MAX_RESPONSE_BODY {
                return (502, "relay: upstream response too large".into());
            }
            buf.extend_from_slice(&chunk);
        }
        (status, String::from_utf8_lossy(&buf).into_owned())
    }
}

/// The only fields a worker's request body may carry: what re's own client sends.
pub const ALLOWED_FIELDS: &[&str] = &[
    "model",
    "messages",
    "stream",
    "stream_options",
    "temperature",
    "top_p",
    "top_k",
    "max_tokens",
    "reasoning_effort",
    "tools",
    "tool_choice",
];

/// The most completion tokens one forwarded request may ask for; a request without
/// `max_tokens` gets this.
pub const MAX_OUTPUT_TOKENS: u64 = 16_384;

/// A request body may carry only [`ALLOWED_FIELDS`], with the types re's client sends:
/// `messages` and `tools` are arrays, `stream` a boolean, `max_tokens` a whole number, and
/// `stream_options` at most `include_usage`.
fn check_fields(obj: &serde_json::Map<String, Value>) -> Result<(), String> {
    if let Some(k) = obj.keys().find(|k| !ALLOWED_FIELDS.contains(&k.as_str())) {
        return Err(format!("a request with the field {k:?}"));
    }
    let bad_type = |k: &str, ok: fn(&Value) -> bool| obj.get(k).is_some_and(|v| !ok(v));
    for (k, ok) in [
        ("messages", Value::is_array as fn(&Value) -> bool),
        ("tools", Value::is_array),
        ("stream", Value::is_boolean),
        ("max_tokens", Value::is_u64),
    ] {
        if bad_type(k, ok) {
            return Err(format!("a request whose {k} has the wrong type"));
        }
    }
    if !obj.get("messages").is_some_and(Value::is_array) {
        return Err("a request without messages".into());
    }
    if let Some(opts) = obj.get("stream_options") {
        let only_usage = opts
            .as_object()
            .is_some_and(|o| o.keys().all(|k| k == "include_usage"));
        if !only_usage {
            return Err("a request with stream_options other than include_usage".into());
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "host_tests.rs"]
mod tests;

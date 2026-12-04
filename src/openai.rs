//! OpenAI-compatible `/v1/chat/completions` streaming client.
//!
//! [`LlmClient::chat_stream`] performs the request and hands back an [`EventSource`] that
//! yields parsed chunk events one at a time (pull model — no channels). Tool-call deltas
//! arrive incrementally; merge them with [`AssistantTurn::apply`].

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use futures_util::StreamExt;
use serde_json::Value;

/// Idle timeout between SSE chunks. A local server is silent during prefill but should
/// not stall for minutes mid-stream.
const CHUNK_IDLE: Duration = Duration::from_secs(300);

/// How often a blocked chunk read wakes up to re-check the cancel flag, so Esc
/// takes effect within ~100 ms even when the server sends nothing at all.
const CANCEL_POLL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone)]
pub struct SamplingParams {
    pub temperature: f32,
    pub top_p: f32,
    /// `None` = do not send the field at all.
    pub top_k: Option<i64>,
    pub max_tokens: u32,
}

#[derive(Debug)]
pub enum ChunkEvent {
    Token(String),
    /// A reasoning/thinking token (`delta.reasoning_content`, DeepSeek-style;
    /// some servers use `delta.thinking`). Kept separate from content so the UI
    /// can render it de-emphasized.
    Reasoning(String),
    ToolCallDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments: String,
    },
    Done {
        finish_reason: Option<String>,
        /// (prompt, completion) tokens when the server reports usage.
        usage: Option<(u64, u64)>,
    },
}

/// Accumulates one assistant turn from streamed deltas.
#[derive(Debug, Default)]
pub struct AssistantTurn {
    pub content: String,
    /// Accumulated reasoning/thinking text (models that stream it).
    pub reasoning: String,
    pub tool_calls: Vec<ToolCallPart>,
    pub finish_reason: Option<String>,
    pub usage: Option<(u64, u64)>,
}

#[derive(Debug, Clone, Default)]
pub struct ToolCallPart {
    pub id: String,
    pub name: String,
    /// Raw JSON string; complete only once the stream ends.
    pub arguments: String,
}

impl AssistantTurn {
    pub fn apply(&mut self, ev: &ChunkEvent) {
        match ev {
            ChunkEvent::Token(t) => self.content.push_str(t),
            ChunkEvent::Reasoning(t) => self.reasoning.push_str(t),
            ChunkEvent::ToolCallDelta {
                index,
                id,
                name,
                arguments,
            } => {
                if self.tool_calls.len() <= *index {
                    self.tool_calls
                        .resize_with(index + 1, ToolCallPart::default);
                }
                let t = &mut self.tool_calls[*index];
                if let Some(i) = id.as_deref().filter(|i| !i.is_empty()) {
                    t.id.push_str(i);
                }
                if let Some(n) = name.as_deref().filter(|n| !n.is_empty()) {
                    t.name.push_str(n);
                }
                t.arguments.push_str(arguments);
            }
            ChunkEvent::Done {
                finish_reason,
                usage,
            } => {
                self.finish_reason = finish_reason.clone();
                if let Some(u) = usage {
                    self.usage.replace(*u);
                }
            }
        }
    }

    /// `true` when the server asked us to run tools.
    pub fn wants_tools(&self) -> bool {
        !self.tool_calls.is_empty() || self.finish_reason.as_deref() == Some("tool_calls")
    }
}

type Body = futures_util::stream::BoxStream<'static, Result<bytes::Bytes, reqwest::Error>>;

/// Pull-style iterator over the parsed SSE stream of one chat request.
pub struct EventSource {
    body: Body,
    buf: String,
    pending: VecDeque<ChunkEvent>,
    /// Set once `[DONE]` or EOF is seen; `None` is only returned after `pending` drains.
    done: bool,
}

impl EventSource {
    /// Next parsed event, or `None` when the stream ended (`[DONE]`, EOF, or cancel).
    pub async fn next_event(&mut self, cancel: &AtomicBool) -> Result<Option<ChunkEvent>> {
        let mut last_data = Instant::now();
        loop {
            if let Some(ev) = self.pending.pop_front() {
                return Ok(Some(ev));
            }
            if self.done {
                return Ok(None); // [DONE]/EOF and every parsed event has been delivered
            }
            if cancel.load(Ordering::Relaxed) {
                return Ok(None); // body dropped → request aborted server-side
            }
            let chunk = tokio::select! {
                r = self.body.next() => match r {
                    Some(Ok(b)) => b,
                    Some(Err(e)) => return Err(anyhow!("stream error: {e}")),
                    None => {
                        // body finished (server may omit [DONE]) — drain pending first
                        self.done = true;
                        continue;
                    }
                },
                _ = tokio::time::sleep(CANCEL_POLL) => {
                    if cancel.load(Ordering::Relaxed) {
                        return Ok(None);
                    }
                    if last_data.elapsed() > CHUNK_IDLE {
                        return Err(anyhow!(
                            "server stalled (no data for {}s)",
                            CHUNK_IDLE.as_secs()
                        ));
                    }
                    continue; // no data yet — re-check cancel on next tick
                }
            };
            last_data = Instant::now();
            self.buf.push_str(&String::from_utf8_lossy(&chunk));

            while let Some(nl) = self.buf.find('\n') {
                let line: String = self.buf.drain(..=nl).collect();
                if sse_line_is_done(line.trim_end_matches(['\r', '\n'])) {
                    // [DONE] — stop parsing this buffer; pending events still drain first
                    self.done = true;
                    break;
                }
                match sse_data_payload(line.trim_end_matches(['\r', '\n']))? {
                    Some(data) => self.pending.extend(parse_chunk(&data)?),
                    None => {} // comments / separators / other event fields
                }
            }
        }
    }
}

pub struct LlmClient {
    http: reqwest::Client,
    base_url: String,
    token: Option<String>,
}

impl LlmClient {
    pub fn new(base_url: &str, token: &str) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            // no overall read timeout: inference can take minutes; idle guard is per-chunk
            .build()
            .expect("reqwest client");
        Self {
            http,
            base_url: base_url.trim().trim_end_matches('/').to_string(),
            token: if token.is_empty() {
                None
            } else {
                Some(token.to_string())
            },
        }
    }

    /// POST a streaming chat completion. Resolves once response headers arrive; consume
    /// the body via [`EventSource::next_event`].
    pub async fn chat_stream(
        &self,
        model: &str,
        messages: &[Value],
        tools: &[Value],
        params: &SamplingParams,
    ) -> Result<EventSource> {
        let mut body = serde_json::json!({
            "model": model,
            "messages": messages,
            "stream": true,
            "temperature": params.temperature,
            "top_p": params.top_p,
            "max_tokens": params.max_tokens,
        });
        if let Some(k) = params.top_k {
            body["top_k"] = serde_json::json!(k);
        }
        if !tools.is_empty() {
            body["tools"] = Value::Array(tools.to_vec());
        }

        let mut req = self
            .http
            .post(format!("{}/v1/chat/completions", self.base_url));
        if let Some(t) = &self.token {
            req = req.header(reqwest::header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let resp = req.json(&body).send().await.with_context(|| {
            format!(
                "cannot reach server at {} (is llmster running? try `re probe`)",
                self.base_url
            )
        })?;

        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "chat request failed: HTTP {}: {}",
                status.as_u16(),
                snippet(&text)
            ));
        }

        Ok(EventSource {
            body: resp.bytes_stream().boxed(),
            buf: String::new(),
            pending: VecDeque::new(),
            done: false,
        })
    }
}

/// True when this SSE line is the terminal `data: [DONE]` marker.
fn sse_line_is_done(line: &str) -> bool {
    line.strip_prefix("data:")
        .is_some_and(|p| p.trim() == "[DONE]")
}

/// Extract a data payload from one SSE line; None for comments/separators/other fields.
fn sse_data_payload(line: &str) -> Result<Option<String>> {
    if let Some(payload) = line.strip_prefix("data:") {
        let payload = payload.trim();
        return Ok(if payload.is_empty() {
            None
        } else {
            Some(payload.to_string())
        });
    }
    Ok(None) // `:` comments, blank separators, event:/id: lines — nothing for chat streams
}

/// Parse one data payload (a JSON chunk) into zero or more events. Pure and testable.
fn parse_chunk(data: &str) -> Result<Vec<ChunkEvent>> {
    let v: Value = serde_json::from_str(data).with_context(|| format!("bad SSE json: {data}"))?;
    let mut out = Vec::new();

    if let Some(usage) = v.get("usage") {
        let p = usage
            .get("prompt_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let c = usage
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if p + c > 0 {
            out.push(ChunkEvent::Done {
                finish_reason: None,
                usage: Some((p, c)),
            });
        }
    }

    for choice in v
        .get("choices")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(fr) = choice.pointer("/finish_reason").and_then(Value::as_str) {
            out.push(ChunkEvent::Done {
                finish_reason: Some(fr.to_string()),
                usage: None,
            });
        }
        if let Some(delta) = choice.get("delta") {
            if let Some(t) = delta.get("content").and_then(Value::as_str) {
                if !t.is_empty() {
                    out.push(ChunkEvent::Token(t.to_string()));
                }
            }
            // Reasoning models stream the chain of thought separately. DeepSeek
            // uses `reasoning_content`; some OpenAI-compatible servers use `thinking`.
            let reasoning = delta
                .get("reasoning_content")
                .or_else(|| delta.get("thinking"))
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty());
            if let Some(t) = reasoning {
                out.push(ChunkEvent::Reasoning(t.to_string()));
            }
            for tc in delta
                .get("tool_calls")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let index = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let id = tc.get("id").and_then(Value::as_str).map(str::to_string);
                let name = tc
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let args = tc
                    .pointer("/function/arguments")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                out.push(ChunkEvent::ToolCallDelta {
                    index,
                    id,
                    name,
                    arguments: args.to_string(),
                });
            }
        }
    }
    Ok(out)
}

fn snippet(s: &str) -> String {
    let s = s.trim();
    if s.chars().count() > 400 {
        format!("{}…", s.chars().take(400).collect::<String>())
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(json_lines: &[&str]) -> AssistantTurn {
        let mut turn = AssistantTurn::default();
        for line in json_lines {
            for ev in parse_chunk(line).unwrap() {
                turn.apply(&ev);
            }
        }
        turn
    }

    #[test]
    fn sse_line_classification() {
        assert!(sse_line_is_done("data: [DONE]\r\n"));
        assert!(!sse_line_is_done("data: {}"));
        assert_eq!(sse_data_payload(": keep-alive").unwrap(), None);
        assert_eq!(sse_data_payload("").unwrap(), None);
        assert_eq!(sse_data_payload("event: x").unwrap(), None);
        let p = sse_data_payload("data: {\"a\":1}\n").unwrap().unwrap();
        assert_eq!(p, "{\"a\":1}");
    }

    #[test]
    fn token_stream_accumulates() {
        let turn = feed(&[
            r#"{"choices":[{"delta":{"content":"He"},"index":0}]}"#,
            r#"{"choices":[{"delta":{"content":"llo"},"index":0}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        ]);
        assert_eq!(turn.content, "Hello");
        assert_eq!(turn.finish_reason.as_deref(), Some("stop"));
        assert!(!turn.wants_tools());
    }

    #[test]
    fn reasoning_content_streams_separately() {
        let turn = feed(&[
            r#"{"choices":[{"delta":{"reasoning_content":"Let me "},"index":0}]}"#,
            r#"{"choices":[{"delta":{"content":"42"},"index":0}]}"#,
            r#"{"choices":[{"delta":{"thinking":"think"},"index":0}]}"#,
        ]);
        assert_eq!(turn.reasoning, "Let me think");
        assert_eq!(turn.content, "42"); // reasoning never leaks into content
    }

    #[test]
    fn tool_call_delta_merge_by_index() {
        let turn = feed(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"read","arguments":""}}]},"index":0}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"pa"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"call_b","type":"function","function":{"name":"edit","arguments":""}}]},"index":0}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"a.rs\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"function":{"arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
        ]);
        assert_eq!(turn.tool_calls.len(), 2);
        assert_eq!(turn.tool_calls[0].id, "call_a");
        assert_eq!(turn.tool_calls[0].name, "read");
        let args: Value = serde_json::from_str(&turn.tool_calls[0].arguments).unwrap();
        assert_eq!(args["path"], "a.rs");
        assert_eq!(turn.tool_calls[1].id, "call_b");
        assert_eq!(turn.tool_calls[1].name, "edit");
        assert!(turn.wants_tools());
        assert_eq!(turn.usage, Some((10, 5)));
    }

    #[test]
    fn sparse_index_resizes() {
        let turn = feed(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":3,"id":"c","function":{"name":"x","arguments":"{}"}}]},"index":0}]}"#,
        ]);
        assert_eq!(turn.tool_calls.len(), 4);
        assert_eq!(turn.tool_calls[3].name, "x");
    }

    #[test]
    fn bad_json_is_error() {
        assert!(parse_chunk("not json").is_err());
    }

    /// Regression: when a single TCP read delivers content + finish + `[DONE]` together,
    /// the already-parsed events must still be delivered before `None`.
    #[tokio::test]
    async fn done_marker_does_not_discard_buffered_events() {
        let payload = concat!(
            "data: ",
            "{\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n",
            "data: ",
            "{\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let body =
            futures_util::stream::iter(vec![Ok::<_, reqwest::Error>(bytes::Bytes::from(payload))])
                .boxed();
        let mut src = EventSource {
            body,
            buf: String::new(),
            pending: VecDeque::new(),
            done: false,
        };
        let cancel = std::sync::Arc::new(AtomicBool::new(false));

        assert!(matches!(
            src.next_event(&cancel).await.unwrap().unwrap(),
            ChunkEvent::Token(t) if t == "hi"
        ));
        assert!(matches!(
            src.next_event(&cancel).await.unwrap().unwrap(),
            ChunkEvent::Done { .. }
        ));
        assert!(src.next_event(&cancel).await.unwrap().is_none());
    }
}

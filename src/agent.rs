//! The agentic loop: user message → streamed assistant turn → tool execution → repeat.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;

use crate::openai::{AssistantTurn, ChunkEvent, LlmClient, ReasoningEffort, SamplingParams};
use crate::tools::Registry;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NoteKind {
    Info,
    Error,
}

/// Events the agent emits to the UI while a turn runs.
#[derive(Debug, Clone)]
pub enum AgentEvent {
    /// A content token from the current assistant message (for live streaming).
    Token(String),
    /// A reasoning/thinking token — rendered de-emphasized, kept out of `content`.
    Reasoning(String),
    ToolStart {
        name: String,
        args_preview: String,
    },
    ToolDone {
        ok: bool,
        summary: String,
        diff: Option<String>,
    },
    Note(NoteKind, String),
    /// Turn complete. Carries the updated conversation history (owned by the UI).
    Finished {
        usage: Option<(u64, u64)>,
        history: Vec<Value>,
    },
}

#[derive(Debug, Clone)]
pub struct TurnConfig {
    pub model: String,
    pub params: SamplingParams,
    pub system_prompt: String,
    /// Thinking level for Qwen4-style models; `None` = don't send the field.
    pub reasoning_effort: Option<ReasoningEffort>,
}

pub struct Agent {
    llm: LlmClient,
    tools: Arc<Registry>,
}

impl Agent {
    pub fn new(llm: LlmClient, tools: Arc<Registry>) -> Self {
        Self { llm, tools }
    }

    /// Run one user turn. Takes ownership of `history` (full conversation; system prompt
    /// excluded — it is prepended from `cfg`) and returns the updated history plus final
    /// token usage. Errors are surfaced as [`AgentEvent::Note`] events so the UI always
    /// ends up unlocked with a consistent transcript.
    pub async fn run_turn(
        &self,
        mut history: Vec<Value>,
        user_input: &str,
        cfg: &TurnConfig,
        tx: UnboundedSender<AgentEvent>,
        cancel: Arc<AtomicBool>,
    ) -> Result<(Vec<Value>, Option<(u64, u64)>)> {
        let start_len = history.len();
        history.push(json!({ "role": "user", "content": user_input }));

        let mut last_usage: Option<(u64, u64)> = None;

        loop {
            if cancel.load(Ordering::Relaxed) {
                self.abort(&mut history, start_len);
                return Ok((history, last_usage));
            }

            // ---- stream one assistant turn -----------------------------------
            let mut request_messages: Vec<Value> =
                vec![json!({ "role": "system", "content": cfg.system_prompt })];
            request_messages.extend_from_slice(&history);
            let tools_spec = self.tools.openai_specs();

            let mut src = match self
                .llm
                .chat_stream(
                    &cfg.model,
                    &request_messages,
                    &tools_spec,
                    &cfg.params,
                    cfg.reasoning_effort,
                )
                .await
            {
                Ok(src) => src,
                Err(e) => {
                    self.abort(&mut history, start_len);
                    let _ = tx.send(AgentEvent::Note(NoteKind::Error, format!("{e:#}")));
                    return Ok((history, last_usage));
                }
            };

            let mut turn = AssistantTurn::default();
            let stream_err: Option<String> = loop {
                match src.next_event(&cancel).await {
                    Ok(Some(ev)) => {
                        match &ev {
                            ChunkEvent::Token(t) => {
                                let _ = tx.send(AgentEvent::Token(t.clone()));
                            }
                            ChunkEvent::Reasoning(t) => {
                                let _ = tx.send(AgentEvent::Reasoning(t.clone()));
                            }
                            _ => {}
                        }
                        turn.apply(&ev);
                    }
                    Ok(None) => break None, // [DONE] / EOF / cancel
                    Err(e) => break Some(format!("{e:#}")),
                }
            };

            match stream_err {
                Some(err) => {
                    self.abort(&mut history, start_len);
                    let _ = tx.send(AgentEvent::Note(
                        NoteKind::Error,
                        format!("stream failed: {err}"),
                    ));
                    return Ok((history, last_usage));
                }
                None => {}
            }

            if cancel.load(Ordering::Relaxed) {
                // Keep any partial assistant text so it is sent on the next turn and the
                // model can finish what it started; in-flight tool-call fragments are
                // dropped (their JSON may be incomplete).
                if !turn.content.is_empty() || !turn.reasoning.is_empty() {
                    history.push(assistant_msg(&turn, false));
                }
                let _ = tx.send(AgentEvent::Note(NoteKind::Info, "cancelled".into()));
                return Ok((history, last_usage));
            }

            last_usage = turn.usage.or(last_usage);

            // ---- branch: tools or final text ----------------------------------
            if turn.wants_tools() {
                // record the assistant message with its tool calls; reasoning is attached
                // and carried forward for the next step (DeepSeek requires it back)
                history.push(assistant_msg(&turn, true));

                for call in &turn.tool_calls {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let args_preview: String = call.arguments.chars().take(140).collect();
                    let _ = tx.send(AgentEvent::ToolStart {
                        name: call.name.clone(),
                        args_preview,
                    });

                    let outcome = match serde_json::from_str::<Value>(&call.arguments) {
                        Ok(args) => self.tools.run(&call.name, &args).await,
                        Err(e) => crate::tools::ToolOutcome {
                            ok: false,
                            output: format!("error: tool arguments are not valid JSON ({e})"),
                            diff: None,
                            summary: String::new(),
                        },
                    };

                    let _ = tx.send(AgentEvent::ToolDone {
                        ok: outcome.ok,
                        summary: if outcome.summary.is_empty() {
                            first_line(&outcome.output)
                        } else {
                            outcome.summary.clone()
                        },
                        diff: outcome.diff.clone(),
                    });

                    history.push(json!({
                        "role": "tool",
                        "tool_call_id": call.id,
                        "content": outcome.output,
                    }));
                }

                if cancel.load(Ordering::Relaxed) {
                    // Roll back to just after the user message: an assistant tool-call
                    // message without all of its tool responses would be rejected on
                    // the next request.
                    self.abort(&mut history, start_len);
                    let _ = tx.send(AgentEvent::Note(NoteKind::Info, "cancelled".into()));
                    return Ok((history, last_usage));
                }
                continue; // next step: model sees the tool results
            }

            // ---- final text ----------------------------------------------------
            history.push(assistant_msg(&turn, false));
            return Ok((history, last_usage));
        }
    }

    /// Roll the conversation back to before this turn (or keep just the user message),
    /// so a failed/cancelled turn leaves no dangling tool calls for the server to reject.
    fn abort(&self, history: &mut Vec<Value>, start_len: usize) {
        // keep at most the original messages + nothing in-flight; user msg was already pushed
        let keep = (start_len + 1).min(history.len());
        history.truncate(keep);
    }
}

/// Build an assistant history entry, attaching `reasoning_content` when the model streamed
/// reasoning (required back by DeepSeek-style servers on tool-carrying requests; harmless —
/// ignored — for others). `with_tools` adds the accumulated tool calls.
fn assistant_msg(turn: &AssistantTurn, with_tools: bool) -> Value {
    let mut msg = json!({
        "role": "assistant",
        "content": if turn.content.is_empty() { Value::Null } else { Value::String(turn.content.clone()) },
    });
    if !turn.reasoning.is_empty() {
        msg["reasoning_content"] = json!(turn.reasoning);
    }
    if with_tools {
        msg["tool_calls"] = json!(
            turn.tool_calls
                .iter()
                .map(|t| json!({
                    "id": t.id,
                    "type": "function",
                    "function": { "name": t.name, "arguments": t.arguments }
                }))
                .collect::<Vec<_>>()
        );
    }
    msg
}

/// First line of a tool output, capped — used for transcript summaries and for
/// rebuilding them from persisted history.
pub(crate) fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").chars().take(100).collect()
}

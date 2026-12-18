//! The agentic loop: user message → streamed assistant turn → tool execution → repeat.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::{Result, bail};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;

use crate::openai::{AssistantTurn, ChunkEvent, LlmClient, ReasoningEffort, SamplingParams};
use crate::tools::Registry;

mod retry;
pub(crate) use retry::until_cancelled;
use retry::{STREAM_MAX_ATTEMPTS, is_transient_transport_error, retry_backoff, wait_to_retry};

/// How many recent messages are kept verbatim when compacting (the split then moves
/// forward to the next user-message boundary so no tool result is orphaned).
pub const COMPACT_KEEP_TAIL: usize = 6;

/// System prompt for the compaction summarization request.
const COMPACTION_PROMPT: &str = "\
You compact a coding agent's conversation history before its context window fills up. \
Write a concise but complete summary of the conversation so far that lets another model \
continue the work seamlessly. Preserve: the user's goals, every decision made, exact file \
paths and identifiers, code changes already applied (with what/why), tool findings that \
matter, and the concrete next steps. Keep names, numbers and paths verbatim — never \
paraphrase them. Output only the summary text, no preamble.";

/// System prompt for the as-you-type prompt continuation request.
const SUGGEST_PROMPT: &str = "\
You autocomplete the message a user is typing to a coding agent. Continue it from exactly \
where it stops, using the conversation for context. Output only the continuation: no quotes, \
no repetition of the typed text, no explanation, at most 12 words, one line. If you cannot \
predict a useful continuation, output nothing.";

/// Recent messages shown to the model as context for a continuation, and the per-message cap.
const SUGGEST_CONTEXT_MESSAGES: usize = 4;
const SUGGEST_CONTEXT_CHARS: usize = 400;
/// Tokens the continuation may use (it is a handful of words).
const SUGGEST_MAX_TOKENS: u32 = 32;

/// Upper bound on the transcript fed to the summarizer (chars). Older content beyond this
/// is dropped from the summary request itself (it is being discarded anyway).
const SUMMARY_INPUT_CAP: usize = 60_000;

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
    /// Estimated prompt size right before a model call. Emitted once per request inside
    /// the agentic loop, so the context meter tracks tool rounds mid-turn instead of only
    /// jumping at the turn boundary.
    ContextEstimate(u64),
    /// A reasoning/thinking token — rendered de-emphasized, kept out of `content`.
    Reasoning(String),
    /// The current model call is being retried after a mid-stream failure: the UI must drop
    /// the partial assistant/thinking text this attempt already showed — the retry streams a
    /// fresh answer and keeping both would duplicate it. Sent before the retry Note; during
    /// a live stream nothing else can follow those blocks, so dropping the trailing ones is
    /// exactly "forget what this attempt displayed".
    StreamReset,
    ToolStart {
        name: String,
        args_preview: String,
    },
    ToolDone {
        ok: bool,
        summary: String,
        diff: Option<String>,
        /// The tool's full output, capped (`cap_output`) — shown by the UI's expand key.
        output: String,
    },
    Note(NoteKind, String),
    /// Turn complete. Carries the updated conversation history (owned by the UI).
    /// `timing` is `(generated_tokens, decode_secs)` measured client-side around the
    /// model streams only — prefill/think/tool time excluded — so tok/s reflects real
    /// generation speed. Token count prefers the server-reported usage; falls back to
    /// counting streamed deltas (content + reasoning).
    Finished {
        usage: Option<(u64, u64)>,
        history: Vec<Value>,
        timing: Option<(u64, f64)>,
    },
    /// Auto-compaction finished. On success `history` is the compacted conversation; on
    /// failure it is empty and `error` explains why (the UI keeps its current history).
    Compacted {
        history: Vec<Value>,
        error: Option<String>,
    },
    /// A background `/login` device flow finished for `host` (None = github.com): the stored
    /// credential on success, a human-readable reason on failure. The UI persists it and
    /// re-resolves the Copilot connection.
    LoginFinished(Option<String>, Result<crate::copilot::StoredAuth, String>),
    /// The model's continuation of the half-typed prompt `typed` (raw text, not yet cleaned).
    /// Stale when the input has moved on; the UI checks.
    PromptSuggestion {
        typed: String,
        completion: String,
    },
    /// Result of a background Copilot quota fetch (`None` = failed or no quota reported).
    Quota(Option<crate::copilot::Quota>),
    /// Token usage of one model call (prompt, completion), as the server reported it. Sent
    /// after every call of a turn, so a headless caller can sum the whole turn.
    Usage {
        prompt: u64,
        completion: u64,
    },
    /// The turn was stopped before its next model call because it had used `max_steps`
    /// (see [`Agent::set_max_steps`]). The history is rolled back as on cancel.
    StepLimit(u32),
    /// The turn was stopped before its next model call because its calls so far used more
    /// than `max_tokens` prompt + completion tokens (see [`Agent::set_max_tokens`]). A call
    /// that reported no usage also stops the turn before the next one: the limit cannot be checked. The
    /// history is rolled back as on cancel.
    TokenLimit(u64),
    /// A tool round of the running turn is complete; the history up to it. A caller can save
    /// it, so a turn that dies later loses no finished round.
    Checkpoint(Vec<Value>),
}

/// What a turn returns: the history, the last call's usage, and the decode timing.
pub type TurnResult = (Vec<Value>, Option<(u64, u64)>, Option<(u64, f64)>);

/// True when the model still owes an answer: the history ends with a user message or a tool
/// result (a turn that stopped on a failed or cancelled model call).
pub fn unanswered(history: &[Value]) -> bool {
    history
        .last()
        .and_then(|m| m["role"].as_str())
        .is_some_and(|r| r == "user" || r == "tool")
}

/// The note that closes a turn left without an answer, so a new user message never follows a
/// tool result (strict servers refuse that order).
pub const UNANSWERED_NOTE: &str = "(The previous turn stopped here, before an answer.)";

/// Before a new user message: close a turn that ended on a tool result with [`UNANSWERED_NOTE`].
pub fn close_unanswered(history: &mut Vec<Value>) {
    if history.last().and_then(|m| m["role"].as_str()) == Some("tool") {
        history.push(json!({ "role": "assistant", "content": UNANSWERED_NOTE }));
    }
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
    /// Behind a mutex so `/login` can swap the client (new Copilot account/endpoint) while
    /// turns run; callers clone it out before awaiting any stream.
    llm: std::sync::Mutex<LlmClient>,
    tools: Arc<Registry>,
    /// Model calls allowed per turn; `None` = unlimited (the interactive default).
    max_steps: Option<u32>,
    /// Prompt + completion tokens allowed per turn, summed over its calls; `None` = unlimited.
    max_tokens: Option<u64>,
    /// Send a failed model call again (see [`Agent::set_retry`]); on by default.
    retry: bool,
}

impl Agent {
    pub fn new(llm: LlmClient, tools: Arc<Registry>) -> Self {
        Self {
            llm: std::sync::Mutex::new(llm),
            tools,
            max_steps: None,
            max_tokens: None,
            retry: true,
        }
    }

    /// Cap the model calls per turn (headless runs). The turn ends with
    /// [`AgentEvent::StepLimit`] instead of making call `max + 1`.
    pub fn set_max_steps(&mut self, max: Option<u32>) {
        self.max_steps = max;
    }

    /// Cap the tokens per turn (headless runs). Checked before each model call, in the
    /// turn itself, so no call is sent once the budget is spent; the turn ends with
    /// [`AgentEvent::TokenLimit`].
    pub fn set_max_tokens(&mut self, max: Option<u64>) {
        self.max_tokens = max;
    }

    /// Whether a failed model call is sent again (transport errors and broken streams, at
    /// most [`STREAM_MAX_ATTEMPTS`] tries). Headless runs turn it off: each try is a billed
    /// request outside the token count, and a budgeted run must not repeat a call on its own.
    pub fn set_retry(&mut self, retry: bool) {
        self.retry = retry;
    }

    /// Replace the client in place (e.g. after re-resolving the Copilot connection).
    pub fn set_llm(&self, llm: LlmClient) {
        *crate::lock_unpoisoned(&self.llm) = llm;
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
    ) -> Result<TurnResult> {
        close_unanswered(&mut history);
        history.push(json!({ "role": "user", "content": user_input }));
        let keep = history.len();
        self.drive(history, keep, cfg, tx, cancel).await
    }

    /// Resume a turn that stopped before the model answered (see [`unanswered`]): the model is
    /// asked again with the history as it is, and no new user message.
    pub async fn continue_turn(
        &self,
        history: Vec<Value>,
        cfg: &TurnConfig,
        tx: UnboundedSender<AgentEvent>,
        cancel: Arc<AtomicBool>,
    ) -> Result<TurnResult> {
        if !unanswered(&history) {
            anyhow::bail!("nothing to continue: the last turn ended with an answer");
        }
        let keep = history.len();
        self.drive(history, keep, cfg, tx, cancel).await
    }

    /// The agentic loop of one turn. A cancel or a budget stop rolls the history back to its
    /// first `keep` messages. A failed model call keeps it as it is: every tool round before
    /// it is complete, so the turn can be continued. After each tool round the history goes
    /// out as [`AgentEvent::Checkpoint`].
    async fn drive(
        &self,
        mut history: Vec<Value>,
        keep: usize,
        cfg: &TurnConfig,
        tx: UnboundedSender<AgentEvent>,
        cancel: Arc<AtomicBool>,
    ) -> Result<TurnResult> {
        let mut last_usage: Option<(u64, u64)> = None;
        // Decode-throughput accounting for the whole turn (all model calls summed):
        // tokens generated and seconds actually spent streaming them.
        let mut gen_tokens: u64 = 0;
        let mut decode_ns: u128 = 0;
        let mut steps: u32 = 0;
        let mut used: u64 = 0;
        // A call that reported no usage leaves --max-tokens uncheckable: no further call.
        let mut unmetered = false;
        // Retries spent on the *current* model call: transient failures before anything
        // reaches the UI are retried with backoff (see the two `continue 'step` sites).
        // Reset after every successful call so each tool round gets a fresh budget.
        let mut attempt = 0usize;
        let max_attempts = if self.retry { STREAM_MAX_ATTEMPTS } else { 1 };

        'step: loop {
            if cancel.load(Ordering::Relaxed) {
                // Between steps every tool round is complete; they stay.
                return Ok((history, last_usage, None));
            }
            steps += 1;
            if let Some(max) = self.max_steps.filter(|m| steps > *m) {
                self.abort(&mut history, keep);
                let _ = tx.send(AgentEvent::StepLimit(max));
                return Ok((history, last_usage, None));
            }
            if let Some(max) = self.max_tokens.filter(|m| used > *m || unmetered) {
                self.abort(&mut history, keep);
                if unmetered {
                    let note =
                        "the server reported no token usage, so the token limit cannot be checked";
                    let _ = tx.send(AgentEvent::Note(NoteKind::Info, note.into()));
                }
                let _ = tx.send(AgentEvent::TokenLimit(max));
                return Ok((history, last_usage, None));
            }

            // ---- stream one assistant turn -----------------------------------
            let mut request_messages: Vec<Value> =
                vec![json!({ "role": "system", "content": cfg.system_prompt })];
            request_messages.extend_from_slice(&history);
            let tools_spec = self.tools.openai_specs();

            // Live context metering: every model call (including tool rounds inside one
            // user turn) refreshes the UI's prompt-size estimate. Without this the bar
            // only counted streamed deltas and badly under-reported agentic turns.
            let _ = tx.send(AgentEvent::ContextEstimate(estimate_history_tokens(
                &request_messages,
            )));

            let llm = crate::lock_unpoisoned(&self.llm).clone();
            // The wait for the response head is cancellable too: a local server can spend
            // minutes in prefill before it sends a byte.
            let opened = until_cancelled(
                llm.chat_stream(
                    &cfg.model,
                    &request_messages,
                    &tools_spec,
                    &cfg.params,
                    cfg.reasoning_effort,
                ),
                &cancel,
            );
            let mut src = match opened.await {
                None => {
                    let _ = tx.send(AgentEvent::Note(NoteKind::Info, "cancelled".into()));
                    return Ok((history, last_usage, None));
                }
                Some(Ok(src)) => src,
                Some(Err(e)) => {
                    // Transport-level failure (connect refused/timed out, TLS, send: no HTTP
                    // answer to this request exists) may be sent again; an HTTP status is the
                    // server's verdict on this request and fails at once. Either way every tool
                    // round so far is complete and stays, so the turn can go on.
                    if !is_transient_transport_error(&e) || attempt + 1 >= max_attempts {
                        let _ = tx.send(AgentEvent::Note(NoteKind::Error, format!("{e:#}")));
                        return Ok((history, last_usage, None));
                    }
                    attempt += 1;
                    let retrying = wait_to_retry(
                        &tx,
                        "connection failed",
                        &format!("{e:#}"),
                        attempt,
                        retry_backoff(attempt),
                        &cancel,
                    )
                    .await;
                    if !retrying {
                        let _ = tx.send(AgentEvent::Note(NoteKind::Info, "cancelled".into()));
                        return Ok((history, last_usage, None));
                    }
                    continue 'step;
                }
            };

            let mut turn = AssistantTurn::default();
            // Decode timing for this model call: first chunk → last chunk. Excludes the
            // request round-trip/prefill before the first token and everything after the
            // stream ends, so the rate is generation speed, not wall-clock-per-turn.
            let mut first_chunk: Option<Instant> = None;
            let mut last_chunk: Option<Instant> = None;
            let mut delta_count: u64 = 0;
            let stream_err: Option<String> = loop {
                match src.next_event(&cancel).await {
                    Ok(Some(ev)) => {
                        let now = Instant::now();
                        if first_chunk.is_none() {
                            first_chunk = Some(now);
                        }
                        last_chunk = Some(now);
                        match &ev {
                            ChunkEvent::Token(t) => {
                                delta_count += 1;
                                let _ = tx.send(AgentEvent::Token(t.clone()));
                            }
                            ChunkEvent::Reasoning(t) => {
                                delta_count += 1;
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

            if let (Some(t0), Some(t1)) = (first_chunk, last_chunk) {
                decode_ns += t1.saturating_duration_since(t0).as_nanos();
                // Server usage is exact; delta counting is the fallback (and includes
                // reasoning tokens, which are generated work too).
                gen_tokens += turn.usage.map_or(delta_count, |(_, c)| c);
            }

            if let Some(err) = stream_err {
                // A retry restarts the request from scratch; whatever this failed attempt
                // already showed is discarded first (StreamReset), so the fresh stream never
                // duplicates it. Tools have not run for this model call, so restarting is safe.
                if attempt + 1 < max_attempts {
                    let _ = tx.send(AgentEvent::StreamReset);
                    attempt += 1;
                    let retrying = wait_to_retry(
                        &tx,
                        "stream failed",
                        &err,
                        attempt,
                        retry_backoff(attempt),
                        &cancel,
                    )
                    .await;
                    if !retrying {
                        let _ = tx.send(AgentEvent::Note(NoteKind::Info, "cancelled".into()));
                        return Ok((history, last_usage, None));
                    }
                    continue 'step;
                }
                // The partial answer is dropped; the complete tool rounds before it stay.
                // os error 110/104: the TCP link died silently (VPN drop, sleep, Wi-Fi switch)
                // and only the OS noticed. Say so — it is not a server or model failure.
                let hint = if err.contains("os error 110") || err.contains("os error 104") {
                    " — connection lost (network dropped; retry the prompt)"
                } else {
                    ""
                };
                let _ = tx.send(AgentEvent::Note(
                    NoteKind::Error,
                    format!("stream failed: {err}{hint}"),
                ));
                return Ok((history, last_usage, None));
            }

            attempt = 0; // this model call completed — the next one gets a fresh retry budget

            if cancel.load(Ordering::Relaxed) {
                // Keep any partial assistant text so it is sent on the next turn and the
                // model can finish what it started; in-flight tool-call fragments are
                // dropped (their JSON may be incomplete).
                if !turn.content.is_empty() || !turn.reasoning.is_empty() {
                    history.push(assistant_msg(&turn));
                }
                let _ = tx.send(AgentEvent::Note(NoteKind::Info, "cancelled".into()));
                return Ok((history, last_usage, None));
            }

            last_usage = turn.usage.or(last_usage);
            unmetered |= turn.usage.is_none();
            if let Some((prompt, completion)) = turn.usage {
                used += prompt + completion;
                let _ = tx.send(AgentEvent::Usage { prompt, completion });
            }

            // ---- branch: tools or final text ----------------------------------
            if turn.wants_tools() {
                // Record the assistant message with its tool calls; reasoning is attached
                // and carried forward for the next step (DeepSeek requires it back). Only
                // named calls are echoed — placeholder parts would break strict servers.
                let round_start = history.len();
                history.push(assistant_msg_with_calls(&turn));

                let calls_owned: Vec<(String, String, String)> = turn
                    .real_tool_calls()
                    .into_iter()
                    .map(|t| (t.id.clone(), t.name.clone(), t.arguments.clone()))
                    .collect();
                for (call_id, call_name, call_args) in &calls_owned {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let args_preview: String = call_args.chars().take(140).collect();
                    let _ = tx.send(AgentEvent::ToolStart {
                        name: call_name.clone(),
                        args_preview,
                    });

                    let outcome = match serde_json::from_str::<Value>(call_args) {
                        Ok(args) => {
                            self.tools
                                .run_with_cancel(call_name, &args, cancel.clone())
                                .await
                        }
                        Err(e) => crate::tools::ToolOutcome {
                            ok: false,
                            output: format!("error: tool arguments are not valid JSON ({e})"),
                            diff: None,
                            summary: String::new(),
                            lsp_before: None,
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
                        output: cap_output(&outcome.output),
                    });

                    history.push(json!({
                        "role": "tool",
                        "tool_call_id": call_id,
                        "content": outcome.output,
                    }));
                }

                if cancel.load(Ordering::Relaxed) {
                    // Drop this round only: an assistant tool-call message without all of
                    // its tool responses would be rejected on the next request. The rounds
                    // before it are complete and stay.
                    history.truncate(round_start);
                    let _ = tx.send(AgentEvent::Note(NoteKind::Info, "cancelled".into()));
                    return Ok((history, last_usage, None));
                }
                let _ = tx.send(AgentEvent::Checkpoint(history.clone()));
                continue; // next step: model sees the tool results
            }

            // ---- final text ----------------------------------------------------
            history.push(assistant_msg(&turn));
            let timing =
                (decode_ns > 0 && gen_tokens > 0).then(|| (gen_tokens, decode_ns as f64 / 1e9));
            return Ok((history, last_usage, timing));
        }
    }

    /// Roll the conversation back to its first `keep` messages (the history before the turn,
    /// with the user message if the turn added one), so a stopped turn leaves no dangling
    /// tool calls.
    fn abort(&self, history: &mut Vec<Value>, keep: usize) {
        history.truncate(keep);
    }

    /// Ask the model how the half-typed prompt `typed` continues, given the tail of `history`.
    /// Returns the raw model text (the caller cleans it). Cheap by construction: a short context,
    /// no tools, no thinking, `SUGGEST_MAX_TOKENS` tokens. Cancel by aborting the task.
    pub async fn complete_prompt(
        &self,
        model: &str,
        history: &[Value],
        typed: &str,
    ) -> Result<String> {
        let tail = &history[history.len().saturating_sub(SUGGEST_CONTEXT_MESSAGES)..];
        let context: Vec<Value> = tail
            .iter()
            .filter(|m| matches!(role_of(m), Some("user") | Some("assistant")))
            .map(|m| {
                let text = m.get("content").and_then(Value::as_str).unwrap_or("");
                json!({ "role": role_of(m).unwrap_or("user"),
                        "content": truncate_chars(text, SUGGEST_CONTEXT_CHARS) })
            })
            .collect();
        let user = format!(
            "Conversation so far:\n{}\nThe user has typed this so far:\n<<<{typed}>>>\nContinue it.",
            render_history_for_summary(&context)
        );
        let messages = vec![
            json!({ "role": "system", "content": SUGGEST_PROMPT }),
            json!({ "role": "user", "content": user }),
        ];
        let params = SamplingParams {
            temperature: 0.2,
            top_p: 1.0,
            top_k: None,
            max_tokens: Some(SUGGEST_MAX_TOKENS),
        };
        let cancel = AtomicBool::new(false);
        let llm = self.llm.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut src = llm
            .chat_stream(model, &messages, &[], &params, Some(ReasoningEffort::None_))
            .await?;
        let mut turn = AssistantTurn::default();
        while let Some(ev) = src.next_event(&cancel).await? {
            turn.apply(&ev);
        }
        Ok(turn.content)
    }

    /// Compact `history`: summarize everything older than the recent tail into one message
    /// and return `[summary-user, ack-assistant] ++ tail`. The tail always starts at a
    /// user-message boundary, so no assistant tool call is ever separated from its tool
    /// results. On any failure the original history is returned untouched (with `Err`),
    /// letting the caller decide whether to keep going.
    pub async fn compact(
        &self,
        history: Vec<Value>,
        cfg: &TurnConfig,
    ) -> Result<(Vec<Value>, Option<(u64, u64)>)> {
        let Some(split) = compaction_split(&history, COMPACT_KEEP_TAIL) else {
            return Ok((history, None)); // too short to be worth compacting
        };
        let transcript = render_history_for_summary(&history[..split]);
        let request_messages = vec![
            json!({ "role": "system", "content": COMPACTION_PROMPT }),
            json!({ "role": "user", "content": transcript }),
        ];

        let cancel = Arc::new(AtomicBool::new(false)); // compaction is short; not cancellable via Esc
        let llm = crate::lock_unpoisoned(&self.llm).clone();
        let mut src = llm
            .chat_stream(&cfg.model, &request_messages, &[], &cfg.params, None)
            .await?;
        let mut turn = AssistantTurn::default();
        loop {
            match src.next_event(&cancel).await {
                Ok(Some(ev)) => turn.apply(&ev),
                Ok(None) => break,
                Err(e) => bail!("compaction stream failed: {e:#}"),
            }
        }
        let summary = turn.content.trim();
        if summary.is_empty() {
            bail!("compaction returned an empty summary");
        }

        let mut new_history = vec![json!({
            "role": "user",
            "content": format!(
                "[Context compacted — automatic summary of the earlier conversation]\n{summary}"
            ),
        })];
        // An assistant ack keeps role alternation strict (some servers reject two
        // consecutive user messages) and costs a handful of tokens per request.
        new_history.push(json!({
            "role": "assistant",
            "content": "Understood — I have the summary and will continue from there."
        }));
        new_history.extend_from_slice(&history[split..]);
        Ok((new_history, turn.usage))
    }
}

/// Split point for compaction: index where the kept tail starts. The tail is at least
/// `keep_tail` messages, extended *backward* to the nearest preceding user-message
/// boundary so tool results are never orphaned from their assistant call and the tail
/// always begins at a clean conversation turn. `None` when there is nothing meaningful
/// to summarize (short history or no user boundary with enough prefix).
pub fn compaction_split(history: &[Value], keep_tail: usize) -> Option<usize> {
    let n = history.len();
    if n <= keep_tail + 2 {
        return None; // everything fits in the tail anyway
    }
    // Start from the earliest acceptable tail position and walk backward to find a
    // user-message boundary. This guarantees the tail includes at least `keep_tail`
    // messages *and* starts at a clean turn, even when the last few messages are all
    // tool/assistant (no user message near the end).
    let mut start = (n - keep_tail).min(n.saturating_sub(1));
    while start > 2 && role_of(&history[start]) != Some("user") {
        start -= 1;
    }
    if start < 2 || role_of(history.get(start).unwrap_or(&Value::Null)) != Some("user") {
        return None; // no user boundary found with enough prefix to summarize
    }
    Some(start)
}

fn role_of(m: &Value) -> Option<&str> {
    m.get("role").and_then(Value::as_str)
}

/// Render messages as plain text for the summarizer. Tool outputs are truncated per
/// message and the whole transcript is capped, so the summary request itself stays small.
pub fn render_history_for_summary(history: &[Value]) -> String {
    let mut out = String::new();
    for m in history {
        match role_of(m) {
            Some("user") | Some("assistant") => {
                let label = if role_of(m) == Some("user") {
                    "USER"
                } else {
                    "ASSISTANT"
                };
                let content = m.get("content").and_then(Value::as_str).unwrap_or("");
                out.push_str(&format!("{label}: {content}\n"));
                if let Some(calls) = m.get("tool_calls").and_then(Value::as_array) {
                    for c in calls {
                        let name = c
                            .pointer("/function/name")
                            .and_then(Value::as_str)
                            .unwrap_or("?");
                        let args = c
                            .pointer("/function/arguments")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        out.push_str(&format!(
                            "  [tool call] {name} {}\n",
                            truncate_chars(args, 200)
                        ));
                    }
                }
            }
            Some("tool") => {
                let content = m.get("content").and_then(Value::as_str).unwrap_or("");
                out.push_str(&format!("TOOL RESULT: {}\n", truncate_chars(content, 500)));
            }
            _ => {} // system / unknown roles are not part of the conversation
        }
    }
    if out.chars().count() > SUMMARY_INPUT_CAP {
        // Keep the most recent content (the oldest is the least relevant). Walk backward
        // by chars so the slice never lands mid-UTF-8-sequence.
        let start = match out.char_indices().rev().nth(SUMMARY_INPUT_CAP - 1) {
            Some((i, _)) => i,
            None => 0,
        };
        out = format!("...(earlier context truncated)...\n{}", &out[start..]);
    }
    out
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    format!("{}…", s.chars().take(max).collect::<String>())
}

/// Rough token estimate for a history (no server round-trip): ~4 chars per token plus a
/// small per-message overhead. Used before the first usage report and after compaction,
/// where the summarizer's own usage no longer describes the new context size.
pub fn estimate_history_tokens(history: &[Value]) -> u64 {
    let mut chars = 0usize;
    for m in history {
        if let Some(s) = m.get("content").and_then(Value::as_str) {
            chars += s.chars().count();
        }
        if let Some(calls) = m.get("tool_calls").and_then(Value::as_array) {
            for c in calls {
                if let Some(a) = c.pointer("/function/arguments").and_then(Value::as_str) {
                    chars += a.chars().count();
                }
            }
        }
    }
    chars as u64 / 4 + history.len() as u64
}

/// Build an assistant history entry (no tool calls), attaching `reasoning_content` when
/// the model streamed reasoning (required back by DeepSeek-style servers on
/// tool-carrying requests; harmless — ignored — for others). Tool-carrying turns use
/// [`assistant_msg_with_calls`] instead.
fn assistant_msg(turn: &AssistantTurn) -> Value {
    let mut msg = json!({
        "role": "assistant",
        "content": if turn.content.is_empty() { Value::Null } else { Value::String(turn.content.clone()) },
    });
    if !turn.reasoning.is_empty() {
        msg["reasoning_content"] = json!(turn.reasoning);
    }
    msg
}

/// Assistant entry carrying the accumulated (named, id-assigned) tool calls plus any
/// streamed reasoning — see `assistant_msg` for the reasoning note.
fn assistant_msg_with_calls(turn: &AssistantTurn) -> Value {
    let calls_json: Vec<Value> = turn
        .real_tool_calls()
        .iter()
        .map(|t| {
            json!({
                "id": t.id,
                "type": "function",
                "function": { "name": t.name, "arguments": t.arguments }
            })
        })
        .collect();
    let mut msg = assistant_msg(turn);
    msg["tool_calls"] = Value::Array(calls_json);
    msg
}

/// Most of a tool's output the UI keeps for display (the model still sees all of it).
const OUTPUT_KEEP_CHARS: usize = 8_000;

/// Marker appended when [`cap_output`] actually cut something, so the UI never shows a
/// silently-truncated blob that looks like complete output.
const TRUNCATION_MARKER: &str = "\n… [output truncated]";

/// `s` cut to `OUTPUT_KEEP_CHARS` on a char boundary; a truncation marker is appended
/// when content was actually dropped.
pub(crate) fn cap_output(s: &str) -> String {
    if s.chars().count() <= OUTPUT_KEEP_CHARS {
        return s.to_string();
    }
    let mut out: String = s.chars().take(OUTPUT_KEEP_CHARS).collect();
    out.push_str(TRUNCATION_MARKER);
    out
}

/// First line of a tool output, capped — used for transcript summaries and for
/// rebuilding them from persisted history.
pub(crate) fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").chars().take(100).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn user(s: &str) -> Value {
        json!({ "role": "user", "content": s })
    }
    fn assistant_tool_call(id: &str) -> Value {
        json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{ "id": id, "type": "function",
                "function": { "name": "read", "arguments": "{\"path\":\"a.rs\"}" } }]
        })
    }
    fn tool_result(id: &str) -> Value {
        json!({ "role": "tool", "tool_call_id": id, "content": "file contents here" })
    }

    #[test]
    fn split_returns_none_for_short_histories() {
        let h = vec![user("a"), user("b")];
        assert_eq!(compaction_split(&h, COMPACT_KEEP_TAIL), None);
        // keep_tail + 2 messages is still "everything fits"
        let h: Vec<Value> = (0..COMPACT_KEEP_TAIL + 2)
            .map(|i| user(&i.to_string()))
            .collect();
        assert_eq!(compaction_split(&h, COMPACT_KEEP_TAIL), None);
    }

    #[test]
    fn split_moves_backward_to_a_user_boundary() {
        // Layout (keep_tail = 6): u0..u3, [call,result], u4..u7 → n=10, naive tail start
        // is index 4 — the assistant tool call. The split must move *backward* to the
        // nearest preceding user message so the kept tail starts at a clean turn boundary.
        let mut h: Vec<Value> = (0..4).map(|i| user(&format!("u{i}"))).collect();
        h.push(assistant_tool_call("c1"));
        h.push(tool_result("c1"));
        for i in 4..8 {
            h.push(user(&format!("u{i}")));
        }
        assert_eq!(h.len(), 10);
        let split = compaction_split(&h, COMPACT_KEEP_TAIL).expect("a split");
        // Backward from index 4: history[4] is assistant (tool call), history[3] is u3 → split=3
        assert_eq!(split, 3);
        assert_eq!(role_of(&h[split]), Some("user"));
    }

    #[test]
    fn split_finds_user_boundary_when_tail_has_none() {
        // The bug that caused auto-compaction to never fire: last messages are all
        // tool/assistant with no user near the end. Backward scan must still find one.
        let mut h = vec![user("start"), user("second")];
        for i in 0..8 {
            h.push(assistant_tool_call(&format!("c{i}")));
            h.push(tool_result(&format!("c{i}")));
        }
        // n=18, keep_tail=6 → naive start=12 (tool result). Walk backward: indices 12..2
        // are all tool/assistant until index 1 ("second"). Split should be 1... but that's <2.
        // Actually index 0 is "start", index 1 is "second". start must be >=2, so None.
        // Add more user messages at the front to make a valid split possible.
        let mut h2 = vec![user("a"), user("b"), user("c")];
        for i in 0..8 {
            h2.push(assistant_tool_call(&format!("c{i}")));
            h2.push(tool_result(&format!("c{i}")));
        }
        // n=19, keep_tail=6 → naive start=13. Backward: 13(tool),12(assist),...,3(user "c").
        let split =
            compaction_split(&h2, COMPACT_KEEP_TAIL).expect("split found via backward scan");
        assert_eq!(role_of(&h2[split]), Some("user"));
        assert!(split >= 2);
    }

    #[test]
    fn split_never_orphans_a_tool_result() {
        // history: user, [call,result] x N — every possible tail start keeps pairs whole.
        let mut h = vec![user("start")];
        for i in 0..6 {
            h.push(assistant_tool_call(&format!("c{i}")));
            h.push(tool_result(&format!("c{i}")));
        }
        if let Some(split) = compaction_split(&h, COMPACT_KEEP_TAIL) {
            assert_eq!(role_of(&h[split]), Some("user"));
        }
    }

    #[test]
    fn summary_render_covers_roles_and_truncates() {
        let h = vec![
            user("fix the bug in src/main.rs"),
            json!({ "role": "assistant", "content": "on it", "reasoning_content": "hidden" }),
            assistant_tool_call("c1"),
            tool_result("c1"),
        ];
        let text = render_history_for_summary(&h);
        assert!(text.contains("USER: fix the bug in src/main.rs"));
        assert!(text.contains("ASSISTANT: on it"));
        assert!(text.contains("[tool call] read"));
        assert!(text.contains("TOOL RESULT: file contents here"));
        // reasoning is chain-of-thought, not conversation — kept out of the summary input
        assert!(!text.contains("hidden"));

        let long = user(&"x".repeat(2000));
        let text = render_history_for_summary(&[long]);
        assert!(text.len() < 3000); // content itself is not truncated for user messages,
        // but tool results are — sanity-check the cap path below.
    }

    #[test]
    fn summary_input_is_capped() {
        let big: Vec<Value> = (0..200).map(|_| user(&"y".repeat(1000))).collect();
        let text = render_history_for_summary(&big);
        assert!(text.chars().count() <= SUMMARY_INPUT_CAP + 64);
    }

    #[test]
    fn estimate_tokens_scales_with_content() {
        assert_eq!(estimate_history_tokens(&[]), 0);
        let small = vec![user("hello")];
        let big = vec![user(&"z".repeat(4000))];
        let e_small = estimate_history_tokens(&small);
        let e_big = estimate_history_tokens(&big);
        assert!(e_big > e_small * 10);
        // ~4 chars/token + 1 per message
        assert_eq!(e_small, 5 / 4 + 1);
    }

    #[test]
    fn cap_output_keeps_a_bounded_prefix_on_char_boundaries() {
        assert_eq!(cap_output("short"), "short");
        let long = "é".repeat(OUTPUT_KEEP_CHARS + 50);
        let capped = cap_output(&long);
        // prefix preserved on a char boundary, plus the truncation marker
        assert_eq!(
            capped.chars().count(),
            OUTPUT_KEEP_CHARS + TRUNCATION_MARKER.chars().count()
        );
        assert!(capped.ends_with(TRUNCATION_MARKER));
    }

    #[test]
    fn truncate_chars_marks_cuts() {
        assert_eq!(truncate_chars("abc", 5), "abc");
        assert_eq!(truncate_chars("abcdef", 3), "abc…");
    }

    // ---- retry integration harness -------------------------------------------
    //
    // Tiny TCP servers playing a failing/flaky OpenAI-compatible endpoint on 127.0.0.1,
    // so the whole run_turn path (connect → SSE parse → abort/recover) runs offline.

    fn test_cfg() -> TurnConfig {
        TurnConfig {
            model: "m".into(),
            params: SamplingParams {
                temperature: 0.2,
                top_p: 0.95,
                top_k: None,
                max_tokens: None,
            },
            system_prompt: "sys".into(),
            reasoning_effort: None,
        }
    }

    fn has_note(notes: &[(NoteKind, String)], kind: NoteKind, substr: &str) -> bool {
        notes.iter().any(|(k, t)| *k == kind && t.contains(substr))
    }

    /// Run one turn against `url` and collect the notes the UI would have shown.
    async fn drive(
        url: &str,
        tag: &str,
        cancel: Arc<AtomicBool>,
    ) -> (Vec<Value>, Vec<(NoteKind, String)>) {
        drive_with(url, tag, cancel, true).await
    }

    /// As [`drive`], with the agent's retry switch set to `retry`.
    async fn drive_with(
        url: &str,
        tag: &str,
        cancel: Arc<AtomicBool>,
        retry: bool,
    ) -> (Vec<Value>, Vec<(NoteKind, String)>) {
        let root = std::env::temp_dir().join(format!("re-test-agent-retry-{tag}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut agent = Agent::new(
            LlmClient::new(url, ""),
            Arc::new(Registry::new(root.clone(), &[])),
        );
        agent.set_retry(retry);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (history, _usage, _timing) = agent
            .run_turn(vec![], "go", &test_cfg(), tx, cancel)
            .await
            .unwrap();
        let mut notes = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let AgentEvent::Note(kind, text) = ev {
                notes.push((kind, text));
            }
        }
        std::fs::remove_dir_all(&root).ok();
        (history, notes)
    }

    /// Read one HTTP request (headers + Content-Length body) off the socket and discard it.
    async fn read_request(sock: &mut tokio::net::TcpStream) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let n = sock.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&buf).to_string();
            if let Some(split) = text.find("\r\n\r\n") {
                let len = text[..split]
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|v| v.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if text.len() >= split + 4 + len {
                    return;
                }
            }
        }
    }

    const SSE_HEAD: &str =
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";

    fn sse_answer(content: &str) -> String {
        format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{content}\"}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
        )
    }

    /// First `fail_first` connections are dropped without any answer (transport-level
    /// failure); later ones reply with a canned finished SSE stream. Counts connections.
    async fn flaky_server(fail_first: usize, answer: &'static str) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let conns = Arc::new(AtomicUsize::new(0));
        let counter = conns.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                if counter.fetch_add(1, Ordering::Relaxed) < fail_first {
                    drop(sock); // closed before any response → reqwest transport error
                    continue;
                }
                tokio::spawn(async move {
                    read_request(&mut sock).await;
                    let _ = sock
                        .write_all(format!("{SSE_HEAD}{}", sse_answer(answer)).as_bytes())
                        .await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (url, conns)
    }

    /// Holds each connection open for `hold`, then drops it without answering — a
    /// cancel-settable window for the backoff test. Counts nothing by design.
    async fn slow_drop_server(hold: Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    read_request(&mut sock).await;
                    tokio::time::sleep(hold).await;
                    drop(sock);
                });
            }
        });
        url
    }

    /// Answers every request with `code` and a small JSON body. Counts connections.
    async fn status_server(code: u16) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let conns = Arc::new(AtomicUsize::new(0));
        let counter = conns.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    read_request(&mut sock).await;
                    let body = br#"{"error":"no"}"#;
                    let head = format!(
                        "HTTP/1.1 {code} Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (url, conns)
    }

    /// First `truncate_first` connections send one complete token delta then hang up mid-body
    /// (declared Content-Length far larger than what was written): the client parses the
    /// token, then hits a stream error. Later connections answer with a canned finished SSE
    /// stream. Counts connections.
    async fn truncate_then_server(
        truncate_first: usize,
        answer: &'static str,
    ) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let conns = Arc::new(AtomicUsize::new(0));
        let counter = conns.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let truncate = counter.fetch_add(1, Ordering::Relaxed) < truncate_first;
                tokio::spawn(async move {
                    read_request(&mut sock).await;
                    if truncate {
                        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock
                            .write_all(br#"data: {"choices":[{"delta":{"content":"partial"}}]}"#)
                            .await;
                        let _ = sock.write_all(b"\n\n").await;
                    } else {
                        let _ = sock
                            .write_all(format!("{SSE_HEAD}{}", sse_answer(answer)).as_bytes())
                            .await;
                    }
                    let _ = sock.shutdown().await;
                });
            }
        });
        (url, conns)
    }

    /// Headless runs switch retry off: a failed call is reported once and never sent again,
    /// since every try is a billed request outside the token count.
    #[tokio::test]
    async fn with_retry_off_a_failed_call_is_sent_once() {
        let (url, conns) = flaky_server(1, "Hello").await;
        let (history, notes) =
            drive_with(&url, "no-retry", Arc::new(AtomicBool::new(false)), false).await;
        assert_eq!(conns.load(Ordering::Relaxed), 1, "no second attempt");
        assert_eq!(history.len(), 1, "only the user message: {history:?}");
        assert!(!has_note(&notes, NoteKind::Info, "retry"), "{notes:?}");
        assert!(
            notes.iter().any(|(k, _)| *k == NoteKind::Error),
            "{notes:?}"
        );
    }

    #[tokio::test]
    async fn transient_connect_failure_is_retried_and_the_turn_recovers() {
        let (url, conns) = flaky_server(1, "Hello").await;
        let (history, notes) = drive(&url, "recover", Arc::new(AtomicBool::new(false))).await;
        assert_eq!(
            conns.load(Ordering::Relaxed),
            2,
            "one failed attempt + one retry"
        );
        assert_eq!(
            history
                .last()
                .and_then(|m| m.get("content"))
                .and_then(Value::as_str),
            Some("Hello")
        );
        assert!(has_note(&notes, NoteKind::Info, "retry"), "{notes:?}");
        assert!(notes.iter().all(|(k, _)| *k == NoteKind::Info), "{notes:?}");
    }

    #[tokio::test]
    async fn http_rejection_is_final_and_never_retried() {
        let (url, conns) = status_server(400).await;
        let (history, notes) = drive(&url, "http400", Arc::new(AtomicBool::new(false))).await;
        assert_eq!(
            conns.load(Ordering::Relaxed),
            1,
            "a 4xx verdict must not be re-sent"
        );
        assert!(has_note(&notes, NoteKind::Error, "HTTP 400"), "{notes:?}");
        // the turn rolls back to just the user message — no dangling assistant entry
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].get("role").and_then(Value::as_str), Some("user"));
    }

    #[tokio::test]
    async fn mid_stream_failures_exhaust_the_budget_then_surface() {
        // Every attempt shows a token then dies: still retried (StreamReset clears the shown
        // text each time), but bounded — after the budget the failure surfaces as before.
        let (url, conns) = truncate_then_server(usize::MAX, "never").await;
        let (history, notes) = drive(
            &url,
            "midstream-exhausted",
            Arc::new(AtomicBool::new(false)),
        )
        .await;
        assert_eq!(conns.load(Ordering::Relaxed), STREAM_MAX_ATTEMPTS);
        assert!(
            has_note(&notes, NoteKind::Error, "stream failed"),
            "{notes:?}"
        );
        let retries: Vec<_> = notes
            .iter()
            .filter(|(k, t)| *k == NoteKind::Info && t.contains("retry"))
            .collect();
        assert_eq!(retries.len(), STREAM_MAX_ATTEMPTS - 1, "{notes:?}");
        assert_eq!(history.len(), 1); // rolled back to the user message
    }

    #[tokio::test]
    async fn mid_stream_failure_is_retried_and_the_answer_completes() {
        // The disconnect happens *after* a token was shown: the retry still recovers, and
        // history carries exactly the fresh answer — no duplicated "partial" prefix.
        let (url, conns) = truncate_then_server(1, "Hello").await;
        let (history, notes) =
            drive(&url, "midstream-recover", Arc::new(AtomicBool::new(false))).await;
        assert_eq!(conns.load(Ordering::Relaxed), 2);
        assert_eq!(
            history
                .last()
                .and_then(|m| m.get("content"))
                .and_then(Value::as_str),
            Some("Hello")
        );
        assert!(has_note(&notes, NoteKind::Info, "retry"), "{notes:?}");
        assert!(notes.iter().all(|(k, _)| *k == NoteKind::Info), "{notes:?}");
    }

    #[tokio::test]
    async fn stream_reset_precedes_the_retry_note() {
        // Ordering is the whole point: the UI must clear the shown partial text *before* the
        // retry announcement, or the retried answer would render below a stale duplicate.
        let (url, _conns) = truncate_then_server(1, "Hello").await;
        let root = std::env::temp_dir().join("re-test-agent-retry-order");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let agent = Agent::new(
            LlmClient::new(&url, ""),
            Arc::new(Registry::new(root.clone(), &[])),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        agent
            .run_turn(
                vec![],
                "go",
                &test_cfg(),
                tx,
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .unwrap();
        let mut evs = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            evs.push(ev);
        }
        std::fs::remove_dir_all(&root).ok();
        let reset_at = evs
            .iter()
            .position(|e| matches!(e, AgentEvent::StreamReset));
        let note_at = evs
            .iter()
            .position(|e| matches!(e, AgentEvent::Note(NoteKind::Info, t) if t.contains("retry")));
        let (reset_at, note_at) = (
            reset_at.expect("a StreamReset"),
            note_at.expect("a retry note"),
        );
        assert!(reset_at < note_at, "reset at {reset_at}, note at {note_at}");
    }

    #[tokio::test]
    async fn retries_are_bounded_then_the_failure_surfaces() {
        let (url, conns) = flaky_server(usize::MAX, "never").await;
        let (history, notes) = drive(&url, "exhausted", Arc::new(AtomicBool::new(false))).await;
        assert_eq!(conns.load(Ordering::Relaxed), STREAM_MAX_ATTEMPTS);
        let retries: Vec<_> = notes
            .iter()
            .filter(|(k, t)| *k == NoteKind::Info && t.contains("retry"))
            .collect();
        assert_eq!(retries.len(), STREAM_MAX_ATTEMPTS - 1, "{notes:?}");
        assert!(
            has_note(&notes, NoteKind::Error, "cannot reach"),
            "{notes:?}"
        );
        assert_eq!(history.len(), 1);
    }

    #[tokio::test]
    async fn cancel_during_retry_backoff_ends_the_turn_as_cancelled() {
        // The server holds the connection 200 ms then drops it; Esc lands at 400 ms, inside the
        // 1 s backoff before the retry (a cancel while the request is still opening ends the
        // turn before any retry). The wait must abort as a cancellation: no retry, no error note.
        let url = slow_drop_server(Duration::from_millis(200)).await;
        let cancel = Arc::new(AtomicBool::new(false));
        let setter = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            setter.store(true, Ordering::Relaxed);
        });
        let (history, notes) = drive(&url, "cancel-backoff", cancel).await;
        assert_eq!(history.len(), 1, "rolled back to the user message");
        assert!(has_note(&notes, NoteKind::Info, "retry"), "{notes:?}");
        assert!(has_note(&notes, NoteKind::Info, "cancelled"), "{notes:?}");
        assert!(notes.iter().all(|(k, _)| *k == NoteKind::Info), "{notes:?}");
    }

    #[test]
    fn retry_backoff_doubles_per_attempt() {
        assert_eq!(retry_backoff(1), Duration::from_secs(1));
        assert_eq!(retry_backoff(2), Duration::from_secs(2));
    }

    #[tokio::test]
    async fn transport_classification_sees_reqwest_errors_only() {
        // A real connect failure (nothing listens on port 1) carries reqwest::Error.
        let llm = LlmClient::new("http://127.0.0.1:1", "");
        let err = match llm
            .chat_stream(
                "m",
                &[json!({"role": "user", "content": "x"})],
                &[],
                &test_cfg().params,
                None,
            )
            .await
        {
            Ok(_) => panic!("connecting to port 1 must fail"),
            Err(e) => e,
        };
        assert!(is_transient_transport_error(&err), "{err:#}");
        // An HTTP-status rejection is a plain message — never retried.
        let plain = anyhow::anyhow!("chat request failed: HTTP 400: no");
        assert!(!is_transient_transport_error(&plain));
    }

    #[tokio::test]
    async fn sleep_cancellable_honours_the_flag() {
        let cancel = AtomicBool::new(false);
        let started = Instant::now();
        assert!(retry::sleep_cancellable(Duration::from_millis(120), &cancel).await);
        assert!(started.elapsed() >= Duration::from_millis(100));

        cancel.store(true, Ordering::Relaxed);
        let started = Instant::now();
        assert!(!retry::sleep_cancellable(Duration::from_secs(30), &cancel).await);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "must notice the flag promptly"
        );
    }
}

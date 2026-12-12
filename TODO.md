# TODO — disconnection resilience

Work list for "big sessions / long thinking get disconnected". Saved 2026-12-12 so the
work can be resumed. Status markers: [x] done, [ ] open.

## Done

- [x] **A — bounded auto-retry of transient stream failures** (`Agent::run_turn`, src/agent.rs)
  - connect-phase transport errors (a `reqwest::Error` anywhere in the anyhow chain) are
    retried; HTTP status rejections are deliberate server verdicts and never retried
  - budget: `STREAM_MAX_ATTEMPTS = 3` per model call (reset between tool rounds),
    backoff 1 s → 2 s (`retry_backoff`), Esc-aware waits (`sleep_cancellable`,
    `wait_to_retry` sends an Info note so retries are visible)
- [x] **B1 — mid-stream retry with UI reset** (was: "retries stop after the first token")
  - new `AgentEvent::StreamReset`: sent before every stream-phase retry; the TUI handler
    (`drop_partial_answer` in src/tui/events.rs) pops trailing Assistant/Thinking blocks —
    during a live stream nothing else can follow them, so that is exactly the failed
    attempt's visible output. Counters restart via the ContextEstimate that opens the retry
  - `run_turn`'s stream-error branch now retries regardless of `saw_event` (the old flag is
    gone); safety argument: tools never run mid-stream and history is untouched until a
    stream completes, so restarting cannot duplicate side effects — only display, which
    StreamReset clears
- [x] **B2 — `[server] stream_idle_secs`** (was: "make `CHUNK_IDLE` configurable")
  - default stays 300 s; `LlmClient::with_stream_idle` (clamped >= 1 s) feeds a per-client
    `EventSource.idle`; wired at both client construction sites (tui/run.rs discover_models,
    tui/auth.rs reconnect_copilot); old configs parse unchanged (`#[serde(default)]`)
- [x] **Subagent timeout no longer cancels the parent turn** (src/tools/subagent.rs)
  - bug: on `SUBAGENT_TIMEOUT` expiry `run_one` flipped the *shared* cancel flag — that is
    the parent turn's Esc flag, so one slow subagent aborted every sibling and the whole
    user turn (DESIGN.md always claimed "siblings are unaffected"; the code disagreed)
  - fix: no flip — `tokio::time::timeout` drops the child future anyway, and dropping its
    `EventSource` closes the HTTP request server-side; Esc still unwinds subagents because
    their streams poll the shared flag directly every 100 ms
  - `SUBAGENT_TIMEOUT` raised 300 s → 900 s (a single bash call can burn 300 s by itself)
- [x] tests: retry recovery / 4xx never retried / mid-stream truncation recovers with no
  duplicated prefix / StreamReset precedes the retry note / budget exhaustion surfaces /
  cancel during backoff / backoff doubling / transport classification vs a real refused
  connect / `sleep_cancellable` semantics / configured idle fails a silent server fast /
  `drop_partial_answer` pops exactly the trailing partials / config default+override /
  subagent timeout isolation (parent flag stays clear)
- [x] CHANGELOG + DESIGN.md + README.md updated

## Open — deliberate follow-ups, not started

- [ ] Same retry treatment for `Agent::compact` and `complete_prompt` streams (single-shot
  today; a blip there fails the whole compaction/suggestion)
- [ ] Consider retrying transient *HTTP status* verdicts too — 429/502/503/504 from a proxy
  or a restarting server are retryable by nature, but today only transport-level failures
  (no HTTP answer at all) are retried; 4xx must stay final
- [ ] Revisit `SUBAGENT_TIMEOUT = 900 s` after real big-session use; consider a config key
- [ ] Backoff jitter: omitted on purpose (one client per server, nothing to desynchronize);
  add only if that changes

## Resume notes

- Retry policy lives in the `'step` loop of `run_turn`: an `attempt` counter outside the
  loop (reset after each successful model call) plus two `continue 'step` sites — one for
  connect-phase errors, one for stream errors (which now always send `StreamReset` first).
  Helpers next to the impl: `is_transient_transport_error`, `retry_backoff`, `wait_to_retry`,
  `sleep_cancellable`.
- Classification rule: retryable == transport (`reqwest::Error` in chain) OR any stream-phase
  error while attempts remain. Verified empirically that anyhow's `downcast_ref` and
  `chain().is::<T>()` both see through `.context()` wrappers on this toolchain (1.85).
- UI reset: `AgentEvent::StreamReset` → `drop_partial_answer(&mut app.transcript)`; the only
  exhaustive match on AgentEvent is `apply_agent_event` in src/tui/events.rs.
- Idle guard: `CHUNK_IDLE` (openai.rs) is now just the default; per-stream value rides in
  `EventSource.idle`. The direct EventSource construction in openai.rs tests needs the field.
- Test harnesses: `flaky_server` / `status_server` / `truncate_then_server(n, answer)` /
  `slow_drop_server` in the src/agent.rs tests mod; `hanging_server` in subagent.rs tests;
  silent-after-headers server inline in openai.rs. All plain TCP on 127.0.0.1:0 (tokio "net"
  is enabled transitively via reqwest).
- Known test timing budget added: ~1 s recover, ~3 s exhausted, ~1.2 s idle-guard, rest <0.5 s.
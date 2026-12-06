# re — character-based IDE for local models

A fast, lightweight terminal (character) IDE for chatting with and delegating to local
models served by **llmster** (LM Studio's headless daemon), OpenAI-compatible.

`re` = rust editor: a ratatui TUI around an agent loop that can read, search, write and
edit files in your workspace, run shell commands, show diffs for every mutation, and call
MCP tools defined in TOML config.

## Goals / non-goals

**Goals (v1)**
- Sub-second startup; streaming token output straight from llmster (SSE).
- Auto-detect the *active* model: `GET /api/v1/models` → first LLM with
  `loaded_instances`; fallback to `GET /v1/models` first entry.
- Built-in tools: `search`, `read`, `write`, `edit`, `bash` (shell, timeout-capped),
  `web_fetch` (keyless web search via curl: Bing → DuckDuckGo fallback chain).
  Every file mutation renders a unified diff (inline summary + full-screen viewer).
- MCP servers declared in config (stdio JSON-RPC) become model-callable tools.
- System prompt, sampling params (`temperature`, `top_p`, `top_k`, `max_tokens`),
  thinking level for Qwen4-style models (`reasoning_effort`, cycled at runtime with `ctrl+t`),
  server URL/token all live in one TOML file **and** are editable from the TUI at runtime.

**Non-goals (v1)**: HTTP/SSE MCP transport, image/vision input, remote editors, model
management actions (load/unload) — listed as roadmap.

## Architecture

```mermaid
flowchart LR
  subgraph TUI thread [tokio current_thread runtime]
    EV[crossterm events + AgentEvent mpsc] --> SM[App state machine]
    SM -- draw --> RT[ratatui Terminal]
    SM -- send prompt / cancel | save config | pin model --> AG
  end
  subgraph Agent task [same runtime, spawned]
    AG[Agent loop: stream → tools → repeat] --> OA[OpenAI streaming client]
    AG --> REG[Tool registry]
    REG --> BUILTIN[built-ins search/read/write/edit/bash/web_fetch]
    REG --> MCP[MCP clients ×N]
  end
  OA -- SSE chunks --> SM
  BUILTIN -. diff .-> SM
```

One runtime, two cooperating async tasks. The agent task never touches the terminal; it
emits an `AgentEvent` stream (`Token`, `ToolStart/Done`, `Note`, `Finished`, `Compacted`). Cancellation
is a shared `AtomicBool`; Ctrl+C flips it and drops the SSE body mid-stream. File tools run
via `spawn_blocking`; `bash` is async-native with a per-call timeout (default 60 s, cap
300 s) plus `kill_on_drop`, so neither can stall rendering. Dispatch enforces
`agent.allow_tools`: a tool that exists but is not enabled is refused at call time.

## Modules

| file | responsibility |
|---|---|
| `main.rs` | clap CLI: `re` (chat, default; `--new` skips auto-resume), `re probe`, `re init`, `re config-path`, `re sessions [--rm <id>]`; tracing → `$XDG_STATE_HOME/re/re.log` |
| `config.rs` | TOML schema, defaults, load/save (atomic tmp+rename), path precedence `--config > $RE_CONFIG > ~/.config/re/config.toml` |
| `llmster.rs` | model discovery + active-model detection; server health probe |
| `openai.rs` | `/v1/chat/completions` streaming client: SSE line parser, tool-call delta accumulation by index |
| `agent.rs` | the loop: system+history → stream → execute tool calls → append results → repeat until the model stops calling tools (esc cancels); auto-compaction (`compact`: summarize everything older than a user-boundary tail, protocol-safe) and the chars/4 history token estimator |
| `tools/mod.rs` | registry + built-ins; output contracts (truncation caps, binary detection) |
| `diff.rs` | `similar`-based unified diff (+context 3) and `+N −M` stats |
| `mcp.rs` | stdio JSON-RPC 2.0 client: Content-Length framing, id-correlated requests, initialize handshake, `tools/list`, `tools/call`; dead-process detection |
| `session.rs` | session store + persistence: JSONL files under `$XDG_STATE_HOME/re/sessions/`, pid-file locking with stale reclamation, append-or-atomic-rewrite sync, torn-line tolerance on load |
| `tui/*` | event loop, state machine, views (transcript/input/sidebar/statusline), modals (settings form + prompt editor, diff viewer, models picker, sessions picker, help), line-based renderer for model output (the `OUTPUT_FORMAT` contract appended to every system prompt), theme (dark/light) |

## Config schema (`~/.config/re/config.toml`)

```toml
[server]
url = "http://192.168.2.27:1234"   # llmster base URL, no /v1 suffix
api_token = ""                     # optional Bearer token

[model]
name = ""          # empty = auto-detect active model each start
temperature = 0.2
top_p = 0.95
top_k = 20         # passed through in the request body; servers ignore unknown fields
max_tokens = 4096
# reasoning_effort = "high"   # Qwen4-style thinking level: none|minimal|low|medium|high|xhigh;
                              # omit = don't send (server default); ctrl+t overrides at runtime

[system]
prompt = "You are re, ...see DEFAULT_SYSTEM_PROMPT"

[agent]
allow_tools = ["search", "read", "write", "edit", "bash", "web_fetch"]

[[mcp]]            # repeatable; stdio servers only in v1
name = "myserver"
command = "/usr/local/bin/mcpsrv"
args = []
env = {}
cwd = ""           # optional working directory for the server process

[session]
auto_resume = true   # resume the most recent session for this cwd on start

[context]
auto_compact = true  # summarize older history at a turn boundary when estimated
                     # context reaches threshold × model.max_tokens
threshold = 0.75     # trigger fraction; drawn as the │ marker on the ctx meter

[ui]
theme = "dark"     # dark | light
sidebar = true
```

Save is a full serde round-trip (we own every field) followed by atomic replace. The TUI's
settings view edits a copy; `Ctrl+S` persists and the agent picks it up on the next request
— no restart needed.

`agent.allow_tools` is an explicit allow-list that fully replaces the built-in defaults, so
a config written before a new tool shipped does not pick it up automatically (e.g.
`web_fetch`). Fix: add the name to the list, or delete the key to restore all defaults.

## OpenAI protocol notes

- Request: standard `chat/completions`, `stream: true`. Body always carries `temperature`,
  `top_p`, `max_tokens`; `top_k` is an extra field llmster accepts (LM Studio sampling
  params) and other servers ignore. Thinking level rides as top-level `reasoning_effort`
  (Qwen4-style; llmster validates it server-side — unknown values get a structured 400
  listing the supported set, while `chat_template_kwargs` variants are silently ignored).
- SSE: buffer by `\n`, dispatch on `data:` payloads, terminate on `[DONE]`. A chunk may
  carry both `delta.content` and `delta.tool_calls[]`; tool calls arrive **incrementally**
  (`index` identifies the call; `id`/`name` in the first fragment, `function.arguments` as
  string pieces). The accumulator merges by index into `{id, name, arguments}`.
- `finish_reason`: `stop` (or `end_turn`) → done with text; `tool_calls` → execute and loop.
- Tool round-trip: assistant message keeps its `tool_calls`; each result goes back as a
  `role:"tool"` message with matching `tool_call_id`.

## Tools contract

All paths resolve relative to the app's working directory unless absolute. Output is plain
text for the model, capped (~8 KB search, ~30 KB read) with an explicit truncation note —
models must cope, so caps are stated in tool descriptions.

| tool | args | behavior / diff rule |
|---|---|---|
| `search` | `pattern`, `path?`, `glob?`, `max_results?≤500` | regex over files via `ignore::WalkBuilder` (respects `.gitignore`); skips >1 MB and binary; emits `rel/path:LINE:text`; default 200 results |
| `read` | `path`, `start_line?`, `end_line?` | numbered lines `   12→code`; binary detect = NUL in first 8 KB → error; 30 KB cap with note |
| `write` | `path`, `content` | creates parents; **diff against previous content when the file existed** |
| `edit` | `path`, `old_string`, `new_string`, `replace_all?` | exact literal match; 0 matches → error; >1 without `replace_all` → error with count; returns unified diff of the whole file (context 3) |
| `bash` | `command`, `timeout?≤300s (default 60)` | runs `/bin/sh -c` in the workspace root; output = exit code + stdout/stderr, each stream capped at 8 KB; non-zero exit or timeout → failed outcome with a one-line summary |
| `web_fetch` | `query`, `max_results?≤20 (default 8)` | keyless HTML endpoints fetched via **curl** (its browser-like TLS fingerprint passes bot checks that embedded clients fail), no API: Bing (`www.bing.com/search`) first — real URL decoded from the `u=a1<base64url>` redirect param — then DuckDuckGo (`html.duckduckgo.com/html/`); numbered title/url/snippet lines, snippet capped ~300 chars; 30 s timeout per provider; bot-challenge pages detected and skipped; all providers blocked → error note (rate limited) |

Diff semantics: computed *before* writing for `edit`; after reading old content for
`write`. Diff text is stored on the transcript block, summarized as `+N −M`, viewable in a
full-screen color viewer (`ctrl+d`).

## MCP client

Minimal spec-conformant stdio transport (protocol `2025-06-18`):
spawn → `initialize` request (id-correlated, 10 s timeout) → `notifications/initialized` →
`tools/list`. Each server tool is registered as `mcp__<server>__<tool>` with its original
JSON schema. A dedicated reader task parses Content-Length frames and routes responses to a
pending-id map of oneshots; server notifications are logged, not acted on. If the child dies,
the client marks itself dead: configured tools remain listed (with an error note in the
sidebar) but calls fail fast with `mcp server <name> is down`.

## Sessions

Conversations persist per working directory so a disconnected or killed run loses nothing:
the next start resumes the most recent session for that cwd (unless `--new` or
`[session].auto_resume = false`).

- **Storage**: one JSONL file per session at `$XDG_STATE_HOME/re/sessions/<id>.jsonl`.
  Line 1 is a meta record (`v`, `t:"meta"`, id, created_ms, cwd, model); every later line
  wraps one protocol message as `{v:1, t:"msg", m:<message>}`. Ids are
  `<millis>-<nanos^pid-hex>` — sortable and collision-proof in practice.
- **Sync point**: the file is written only at turn boundaries (`AgentEvent::Finished`),
  mirroring `app.history`. The agent rolls back history on failed/cancelled turns, so a
  persisted file always contains a protocol-consistent conversation the server would
  accept — even if the process dies mid-turn. Sync appends new messages or atomically
  rewrites (tmp + rename) when the tail shrank; no-op when already in sync.
- **Crash safety**: load tolerates a torn final line (dropped); any other parse failure
  skips the file rather than crashing startup.
- **Locking**: `<id>.lock` holds the owning pid. `try_lock` refuses only *live* foreign
  pids, reclaims stale ones (crash), and is re-entrant for its owner. A second `re` in the
  same directory starts fresh instead of double-writing one file; the lock is removed on
  clean exit.
- **Resume**: startup loads the most recent non-empty session for the cwd, replays it into
  the transcript (display state — tool status, summaries — is *derived* from the messages
  via the `error:` prefix convention, never stored), and takes its lock. The title bar
  shows a short session id; `ctrl+o` opens the picker (resume / new / delete-with-confirmation
  / refresh). `re sessions [--rm <id>]` does the same from the shell.

## Context meter & auto-compaction

The sidebar's CONTEXT section carries the context meter (block bar + exact counts, e.g.
`8.2k / 131k tok · auto@75%`): fill = estimated session token usage vs `[model].max_tokens`,
`│` = the `[context].threshold` marker, color zones accent → warning (approaching) →
error (>100%). During a turn the estimate moves live with streamed tokens.

Occupancy is the server-reported `usage.prompt_tokens + completion_tokens` at the last
turn boundary when available, otherwise a chars/4 estimator (`agent::estimate_history_tokens`)
— used before the first report, after compaction (the summarizer's own usage describes the
summary call, not the new conversation), and on resume.

At every turn boundary over `threshold × max_tokens` ([context], default 0.75) — and once
at startup/resume, since a restored session's estimate is known before any request ships —
`Agent::compact` runs: everything older than a recent tail (`COMPACT_KEEP_TAIL`, advanced
forward to a user-message boundary so no tool result is orphaned) is rendered to plain text
(capped, reasoning excluded) and summarized in one tools-less chat request; the new history
is `[summary-user, ack-assistant] ++ tail`. Success replaces `app.history` and persists via
the normal shrink-rewrite sync; failure keeps the conversation untouched, notes the error,
and retries at the next boundary. New turns are blocked while a compaction is in flight.

## TUI state machine

```mermaid
stateDiagram-v2
  Main --> Settings : ctrl+s
  Main --> DiffViewer : ctrl+d (cycles diffs)
  Main --> Models : ctrl+l
  Main --> Sessions : ctrl+o
  Main --> Help : F1 or /help
    Main --> HistorySearch : ctrl+r or /history
  Main --> Generating : Enter (non-empty input)
  Generating --> Main : Finished / Esc cancel
  Settings --> PromptEditor : Enter on prompt field
  PromptEditor --> Settings : Esc
  Settings --> Main : Ctrl+S save / Esc discard
```

Layout: title bar · transcript (scrollable, word-wrapped; tool blocks show status + diff
summary) · input box (multiline: `Ctrl+J` newline, `Enter` send; text word-wraps to the full
terminal width — long words hard-break, wide glyphs count their cells — and Up/Down navigate
*visual* rows keeping their display column; the box grows to a third of the screen) · status line with key hints. Right sidebar (toggle with
`ui.sidebar`) lists models (⚡ = loaded/active) and tools (built-in + per-MCP-server
counts). During generation the title bar shows a spinner; input is locked; `Esc` cancels.

`@path` mentions are expanded on send by `tui/mention.rs` (workspace-only, text-only, size-capped; the typed text is what the transcript and history keep). Keys: `Enter` send · `Tab` complete (`/cmd`, `@file`, bare `src/pa` paths) · `Ctrl+J` newline · arrows/`Home`/`End` caret · `d` diff viewer ·
`s` settings · `m` models (Enter pins model, `a` back to auto) · `t` thinking level cycle
(off → minimal → low → medium → high → xhigh; shown next to the active model in the
sidebar, sent as top-level `reasoning_effort`) · `o` sessions picker ·
`?` help · `Ctrl+Q` quit.

## Error handling

- Server unreachable at start → status line shows the error in red; TUI stays usable for
  config editing and tool browsing; first send retries discovery. `re probe` gives a
  non-TUI diagnostic (exit code 0/1).
- Mid-stream HTTP/SSE failure → assistant block keeps partial text, `Note(error)` appended,
  agent task ends, input unlocks.
- Tool errors are returned to the model as tool results with an `error:` prefix (the model
  can self-correct); only *protocol-level* failures abort the turn.
- Config parse error → CLI prints a clean message and exits non-zero; TUI falls back to
  defaults and offers `s` to fix.

## Testing strategy

Unit: SSE parser (split/multi-line/`[DONE]`, tool-call delta merge incl. split ids), edit
uniqueness semantics, diff stats, config round-trip + defaults for omitted keys
(unknown fields are rejected via `deny_unknown_fields`; includes a `reasoning_effort`
parse/round-trip regression), MCP frame codec
(encode/decode/split frames), web SERP parsers (Bing redirect
base64url decode, DDG `uddg` percent-decode, entity decoding, snippet ownership), thinking-level
enum (wire values match the server-supported set; ctrl+t cycle covers every level), session
store (append vs. rewrite sync, torn-line tolerance, per-cwd listing order, lock
reclamation of dead pids, id uniqueness) and transcript replay from persisted history
(tool status/summary derivation, dangling-call marking). Tab completion is `tui/complete.rs`: context detection (slash at line start, `@token`,
explicit-Tab path tokens), a capped/timed `ignore` walk of the workspace refreshed at most
every 10 s when a session starts, ranking (drill-down for `a/b/c`, tiered fuzzy otherwise) and
the popup state machine, all unit-tested without a terminal; `Completion::key` owns the
popup's key routing so Esc/Up/Down/Enter fall through unchanged when no popup is open.
Input wrapping is a pure module
(`tui/wrap.rs`: row breaking, caret row, cell math) unit-tested directly, plus editor-level
visual-row navigation and `TestBackend` render tests (word boundaries, caret in the spare
column, wide glyphs, height caps).
Ignored live tests (run with `cargo test -- --ignored`) drive the real network: web SERP
fetch through curl and — against a running llmster — that `reasoning_effort: "none"` streams
no reasoning chunks while `"high"` does.
E2E: a local mock llmster (SSE chat completions with one scripted tool call) driven through
the real TUI in a PTY — verify streaming render, tool execution, diff display, settings save.
Session behavior is smoke-tested the same way (pyte screen assertions): auto-resume replay,
`ctrl+o` picker rows/footer, `--new` suppression, input wrapping, and that a
second instance skips a locked session until the first exits cleanly.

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
  `web_search` (keyless web search: Bing → DuckDuckGo fallback chain).
  Every file mutation renders a unified diff (inline summary + full-screen viewer).
- MCP servers declared in config (stdio JSON-RPC) become model-callable tools.
- System prompt, sampling params (`temperature`, `top_p`, `top_k`, `max_tokens`),
  server URL/token all live in one TOML file **and** are editable from the TUI at runtime.

**Non-goals (v1)**: multi-session persistence, HTTP/SSE MCP transport, image/vision
input, remote editors, model management actions (load/unload) — listed as roadmap.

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
    REG --> BUILTIN[built-ins search/read/write/edit/bash]
    REG --> MCP[MCP clients ×N]
  end
  OA -- SSE chunks --> SM
  BUILTIN -. diff .-> SM
```

One runtime, two cooperating async tasks. The agent task never touches the terminal; it
emits an `AgentEvent` stream (`Token`, `ToolStart/Done`, `Note`, `Finished`). Cancellation
is a shared `AtomicBool`; Ctrl+C flips it and drops the SSE body mid-stream. File tools run
via `spawn_blocking`; `bash` is async-native with a per-call timeout (default 60 s, cap
300 s) plus `kill_on_drop`, so neither can stall rendering. Dispatch enforces
`agent.allow_tools`: a tool that exists but is not enabled is refused at call time.

## Modules

| file | responsibility |
|---|---|
| `main.rs` | clap CLI: `re` (chat, default), `re probe`, `re init`, `re config path`; tracing → `$XDG_STATE_HOME/re/re.log` |
| `config.rs` | TOML schema, defaults, load/save (atomic tmp+rename), path precedence `--config > $RE_CONFIG > ~/.config/re/config.toml` |
| `llmster.rs` | model discovery + active-model detection; server health probe |
| `openai.rs` | `/v1/chat/completions` streaming client: SSE line parser, tool-call delta accumulation by index |
| `agent.rs` | the loop: system+history → stream → execute tool calls → append results → repeat until the model stops calling tools (esc cancels) |
| `tools/mod.rs` | registry + built-ins; output contracts (truncation caps, binary detection) |
| `diff.rs` | `similar`-based unified diff (+context 3) and `+N −M` stats |
| `mcp.rs` | stdio JSON-RPC 2.0 client: Content-Length framing, id-correlated requests, initialize handshake, `tools/list`, `tools/call`; dead-process detection |
| `tui/*` | event loop, state machine, views (transcript/input/sidebar/statusline), modals (settings form + prompt editor, diff viewer, models picker, help), line-based renderer for model output (the `OUTPUT_FORMAT` contract appended to every system prompt), theme (dark/light) |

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

[system]
prompt = "You are re, ...see DEFAULT_SYSTEM_PROMPT"

[agent]
allow_tools = ["search", "read", "write", "edit", "bash", "web_search"]

[[mcp]]            # repeatable; stdio servers only in v1
name = "myserver"
command = "/usr/local/bin/mcpsrv"
args = []
env = {}
cwd = ""           # optional working directory for the server process

[ui]
theme = "dark"     # dark | light
sidebar = true
```

Save is a full serde round-trip (we own every field) followed by atomic replace. The TUI's
settings view edits a copy; `Ctrl+S` persists and the agent picks it up on the next request
— no restart needed.

## OpenAI protocol notes

- Request: standard `chat/completions`, `stream: true`. Body always carries `temperature`,
  `top_p`, `max_tokens`; `top_k` is an extra field llmster accepts (LM Studio sampling
  params) and other servers ignore.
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
| `web_search` | `query`, `max_results?≤20 (default 8)` | keyless HTML endpoints, no API: Bing (`www.bing.com/search`) first — real URL decoded from the `u=a1<base64url>` redirect param — then DuckDuckGo (`html.duckduckgo.com/html/`); numbered title/url/snippet lines, snippet capped ~300 chars; fixed 15 s timeout per provider; bot-challenge pages detected and skipped; all providers blocked → error note (rate limited) |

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

## TUI state machine

```mermaid
stateDiagram-v2
  Main --> Settings : ctrl+s
  Main --> DiffViewer : ctrl+d (cycles diffs)
  Main --> Models : ctrl+l
  Main --> Help : ctrl+h
  Main --> Generating : Enter (non-empty input)
  Generating --> Main : Finished / Esc cancel
  Settings --> PromptEditor : Enter on prompt field
  PromptEditor --> Settings : Esc
  Settings --> Main : Ctrl+S save / Esc discard
```

Layout: title bar · transcript (scrollable, word-wrapped; tool blocks show status + diff
summary) · input box (multiline: `Ctrl+J` newline, `Enter` send) · status line with key
hints. Right sidebar (toggle with `ui.sidebar`) lists models (⚡ = loaded/active) and tools
(built-in + per-MCP-server counts). During generation the title bar shows a spinner; input
is locked; `Esc` cancels.

Keys: `Enter` send · `Ctrl+J` newline · arrows/`Home`/`End` caret · `d` diff viewer ·
`s` settings · `m` models (Enter pins model, `a` back to auto) · `?` help · `Ctrl+Q` quit.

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
(unknown fields are rejected via `deny_unknown_fields`), MCP frame codec
(encode/decode/split frames), web SERP parsers (Bing redirect
base64url decode, DDG `uddg` percent-decode, entity decoding, snippet ownership).
E2E: a local mock llmster (SSE chat completions with one scripted tool call) driven through
the real TUI in a PTY — verify streaming render, tool execution, diff display, settings save.

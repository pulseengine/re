# Changelog

All notable changes to this project are documented in this file. The format
follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this
project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- **Copilot usage bar**: the title line shows premium-request consumption after the session id, e.g. `T.U: 142 [=====     ] 300` (label, used, bar, limit). Read from `copilot_internal/user` on the host of the account that serves the models (github.com, GHE Server `/api/v3`, or `api.<tenant>.ghe.com`). Refreshed at start, after login and after each turn (again at about 5 s, 20 s, 1 min and then every minute up to 7 min after the reply, until the figure settles (never before 5½ min, so back-to-back replies are all captured) — the usage API lags by up to ~5 min); a failed refresh keeps the last figure dimmed. `/usage:on` and `/usage:off` toggle it; `[ui] usage_bar` (default `true`) sets the startup state.

## [0.6.0] - 2026-12-13

### Added

- **AGENTS.md project instructions**: rules in an `AGENTS.md` at the launch directory are added to every turn's system prompt, re-read on each prompt so edits apply without a restart.
- **LSP client requests answered**: `re` now responds to `workspace/configuration`, `client/registerCapability` and related server-to-client requests; servers that probe the client start successfully.
- **More language servers**: Go (`gopls`), CSS, HTML and TypeScript 7 joins Rust, Python and JS/TS in the built-in table; a failed server start is no longer retried.
- **LSP diagnostics feed the model**: `write` / `edit` tool results include the language-server errors for the edited file, so the model can fix them immediately.
- **LSP activity display**: the sidebar shows what each running server is doing (`$/progress`: `↻ cargo check 3/10 30%`, indexing labels), and servers report progress instead of looking idle.
- **Ghost-text prompt completion**: word completion learned from your prompt history (`tab` / `→` accepts; `[ui].suggest`).
- **Model prompt continuations** (opt-in): with `[ui].model_suggestions` or `/model-suggestions:on`, the model continues your prompt as you type.
- **Auto-compaction threshold**: `context.threshold` is `"auto"` (75% of the model's window) or a custom fraction (`0.50`, `50%`); older bare-number configs keep working. Both compaction settings are on the `ctrl+s` page.
- **Context window auto-discovery**: the budget comes from the server-reported model window; `[model].max_tokens` is now optional and only sent when set (settings page shows it as `auto`).
- **Copilot account manager**: `/login` overlay with multi-account credentials; a saved login's host is used when `[copilot].enterprise_domain` is empty.
- **MCP framing auto-detection**: NDJSON vs Content-Length framing is detected per server; servers connect concurrently at startup.

### Changed

- Sidebar diagnostics are split by severity: red `⚠N` errors and yellow `~N` warnings instead of one combined count (info/hints not shown).
- Status bar keeps the git branch visible and shows what the turn is doing (`→ your prompt`, running tool name); the thinking level is always visible.
- A failed chat stream reports why (error note in the transcript) instead of failing silently.
- `re sessions` propagates a cwd error instead of silently keying sessions under `"."`; log fallback uses the temp dir portably.
- The binary links the `re` library instead of recompiling modules; integration tests exercise exactly the shipped code.

### Fixed

- Bash tool's file-mtime scan runs off the UI thread (no more input lag on large trees).
- Poisoned mutexes no longer take down the app: a shared `lock_unpoisoned` helper recovers where the data stays usable.

### Documentation

- `AGENTS.md` added to the repository with agent rules; README config section aligned with the settings page and current defaults.

## [0.5.0] - 2026-12-06

First tagged release. See the git history for the full development log leading
up to this point.

[Unreleased]: https://github.com/vkanta/re/compare/v0.6.0...HEAD
[0.6.0]: https://github.com/vkanta/re/releases/tag/v0.6.0
[0.5.0]: https://github.com/vkanta/re/releases/tag/v0.5.0
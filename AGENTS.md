# Project rules for agents

## LSP activity display — do not change, only improve

`re` shows what each running language server is doing right now under its name in the
sidebar (`↻ cargo check 3/10 30%` under `rust-analyzer`, indexing labels under any other
server). This comes from standard LSP `$/progress` notifications:

- The client declares `"window": { "workDoneProgress": true }` for every server at
  initialize (`src/lsp.rs`) and answers `window/workDoneProgress/create`.
- `apply_progress` tracks tasks per server, keyed by nothing server-specific.
- `LspManager::activity()` collects `(name, label)` from all live servers; the sidebar
  renders one `↻ <label>` line under each server that reported work (`lsp_activity_of`
  in `src/tui/render.rs`).

RULES:

1. Do not remove, gate per-server, or alter the behavior of this feature. It is generic
   across all LSP servers (rust-analyzer, pyright, tsserver, gopls, ...) and works for
   any server that sends `$/progress`. Improve it only additively.
2. The status shown next to each service name is currently correct — keep it exactly as
   is. If a future change targets it (wording, placement, extra detail), preserve the
   current correctness first and treat any restructuring as a separate, deliberate step.
3. Tests locking this behavior (do not weaken them): `lsp_activity_is_shown_only_for_a_live_server_that_reported_some`
   in `src/tui/render.rs`, and the `$/progress` tests in `src/lsp.rs`.

FUTURE NOTES (improve later, if ever): richer progress rendering (per-task lines, spinners),
showing completed-task summaries, or surfacing activity outside the sidebar. None of these
should change what is displayed today without explicit discussion.

CODE QUALITY :
1. Each file must contain at most 800 lines (without tests of course), at most 60 lines per function, nested levels at most 4.

//! The interactive terminal UI: app state, startup, event loop and key handling.

mod format;
mod render;
pub mod theme;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::Result;
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyModifiers};
use futures_util::StreamExt;
use ratatui::DefaultTerminal;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

use crate::agent::{Agent, AgentEvent, NoteKind, TurnConfig};
use crate::config::{self, Config};
use crate::llmster::{ModelInfo, ServerClient};
use crate::openai::{LlmClient, SamplingParams};
use crate::tools::Registry;

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

// ---------------------------------------------------------------------------
// Multi-line text editor (logical lines + row/col caret, no wrapping)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Editor {
    pub lines: Vec<String>,
    pub row: usize,
    /// Caret column in characters within `lines[row]`.
    pub col: usize,
}

impl Default for Editor {
    fn default() -> Self {
        Self {
            lines: vec![String::new()],
            row: 0,
            col: 0,
        }
    }
}

impl Editor {
    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    fn line_len(&self, r: usize) -> usize {
        self.lines.get(r).map_or(0, |l| l.chars().count())
    }

    fn col_byte(&self, r: usize, c: usize) -> usize {
        let len = self.line_len(r);
        self.lines[r]
            .chars()
            .take(c.min(len))
            .map(|ch| ch.len_utf8())
            .sum()
    }

    pub fn insert_char(&mut self, ch: char) {
        if ch == '\n' {
            let b = self.col_byte(self.row, self.col);
            let (head, tail) = self.lines[self.row].split_at(b);
            let rest = tail.to_string();
            self.lines[self.row] = head.to_string();
            self.lines.insert(self.row + 1, rest);
            self.row += 1;
            self.col = 0;
        } else {
            let b = self.col_byte(self.row, self.col);
            self.lines[self.row].insert(b, ch);
            self.col += 1;
        }
    }

    pub fn backspace(&mut self) {
        if self.col > 0 {
            let c = self.col - 1;
            let b = self.col_byte(self.row, c);
            let len = self.lines[self.row][b..]
                .chars()
                .next()
                .map_or(0, |ch| ch.len_utf8());
            self.lines[self.row].replace_range(b..b + len, "");
            self.col -= 1;
        } else if self.row > 0 {
            let prev_len = self.line_len(self.row - 1);
            let cur = self.lines.remove(self.row);
            self.lines[self.row - 1].push_str(&cur);
            self.row -= 1;
            self.col = prev_len;
        }
    }

    pub fn delete_forward(&mut self) {
        if self.col < self.line_len(self.row) {
            let b = self.col_byte(self.row, self.col);
            let len = self.lines[self.row][b..]
                .chars()
                .next()
                .map_or(0, |ch| ch.len_utf8());
            self.lines[self.row].replace_range(b..b + len, "");
        } else if self.row + 1 < self.lines.len() {
            let next = self.lines.remove(self.row + 1);
            self.lines[self.row].push_str(&next);
        }
    }

    pub fn move_left(&mut self) {
        if self.col > 0 {
            self.col -= 1;
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.line_len(self.row);
        }
    }

    pub fn move_right(&mut self) {
        if self.col < self.line_len(self.row) {
            self.col += 1;
        } else if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = 0;
        }
    }

    pub fn move_up(&mut self) {
        if self.row > 0 {
            self.row -= 1;
            self.col = self.col.min(self.line_len(self.row));
        }
    }

    pub fn move_down(&mut self) {
        if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = self.col.min(self.line_len(self.row));
        }
    }

    pub fn home(&mut self) {
        self.col = 0;
    }

    pub fn end(&mut self) {
        self.col = self.line_len(self.row);
    }
}

// ---------------------------------------------------------------------------
// Transcript blocks and views
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum Block {
    User(String),
    /// Model chain-of-thought (`reasoning_content`); rendered de-emphasized.
    Thinking {
        text: String,
    },
    Assistant {
        text: String,
    },
    Tool {
        name: String,
        args_preview: String,
        summary: String,
        status: ToolStatus,
        diff: Option<String>,
        diff_stats: Option<(usize, usize)>,
    },
    Note(NoteKind, String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ToolStatus {
    Running,
    Success,
    Failed,
}

#[derive(Debug, Default)]
pub struct SettingsState {
    pub sel: usize,
    /// One text buffer per settings field (see `SETTINGS_FIELDS`), plus the prompt row.
    pub edits: [String; 7],
}

#[derive(Debug, Clone)]
pub struct PromptEditState {
    pub editor: Editor,
    pub scroll_row: usize,
}

#[derive(Debug, Clone)]
pub struct DiffState {
    pub block_idx: usize,
    pub scroll: usize,
}

#[derive(Debug, Default)]
pub struct ModelState {
    pub sel: usize,
}

pub enum View {
    Main,
    Settings(SettingsState),
    PromptEditor(PromptEditState),
    Diff(DiffState),
    Models(ModelState),
    Help,
}

impl Default for View {
    fn default() -> Self {
        View::Main
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum MsgKind {
    Info,
    Error,
}

pub struct App {
    pub cfg: Config,
    pub cfg_path: PathBuf,
    pub models: Vec<ModelInfo>,
    /// Resolved model id for the current server (None = unresolved / auto failed).
    pub active_model: Option<String>,
    pub mcp_status: Vec<(String, bool)>,
    pub transcript: Vec<Block>,
    /// Wrapped line count per block at `measure_width` (0 = stale).
    pub block_heights: Vec<usize>,
    pub measure_width: u16,
    pub history: Vec<Value>,
    pub input: Editor,
    pub generating: bool,
    pub cancel: Arc<AtomicBool>,
    pub agent_tx: UnboundedSender<AgentEvent>,
    pub agent: Arc<Agent>,
    pub view: View,
    /// Position within the list of diff-bearing tool blocks for `d` cycling.
    pub diff_cycle_idx: usize,
    pub status_msg: Option<(String, MsgKind)>,
    /// Transcript offset from top; only meaningful when `!at_bottom`.
    pub scroll: usize,
    pub at_bottom: bool,
    pub frame_count: usize,
    /// When the current turn started; None when idle (drives tokens/sec).
    pub turn_start: Option<Instant>,
    /// Content tokens streamed so far in the current turn.
    pub tokens_this_turn: u64,
}

// ---------------------------------------------------------------------------
// Startup
// ---------------------------------------------------------------------------

/// Run the interactive TUI. `config_override` is the `--config` path if given.
pub async fn run_app(config_override: Option<PathBuf>) -> Result<()> {
    let cfg_path = config::config_path(config_override.as_deref())?;
    let cfg = if cfg_path.exists() {
        Config::load(&cfg_path)?
    } else {
        Config::default()
    };

    // Tool registry + MCP servers (best effort: failures become notes, never abort startup).
    let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut registry = Registry::new(root.clone(), &cfg.agent.allow_tools);
    let mut mcp_status: Vec<(String, bool)> = Vec::new();
    for entry in cfg.mcp.iter() {
        match crate::mcp::connect(entry).await {
            Ok(client) => {
                let tools = client.tools();
                registry.add_mcp(entry.name.clone(), tools, client);
                mcp_status.push((entry.name.clone(), true));
            }
            Err(e) => {
                tracing::warn!(server = %entry.name, "mcp connect failed: {e:#}");
                mcp_status.push((entry.name.clone(), false));
            }
        }
    }

    // Model discovery (best effort).
    let server = ServerClient::new(&cfg.server.url, &cfg.server.api_token);
    let mut models: Vec<ModelInfo> = Vec::new();
    if let Ok(list) = server.list_models().await {
        models = list;
    } else {
        tracing::warn!("model listing failed for {}", cfg.server.url);
    }
    let active_model = match server.resolve_model(&cfg.model.name).await {
        Ok((id, _)) => Some(id),
        Err(e) => {
            tracing::warn!("model resolve failed: {e:#}");
            None
        }
    };

    let llm = LlmClient::new(&cfg.server.url, &cfg.server.api_token);
    let agent = Arc::new(Agent::new(llm, Arc::new(registry)));

    let (agent_tx, _rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
    let mut app = App {
        cfg_path: cfg_path.clone(),
        models,
        active_model,
        mcp_status,
        transcript: Vec::new(),
        block_heights: Vec::new(),
        measure_width: 0,
        history: Vec::new(),
        input: Editor::default(),
        generating: false,
        cancel: Arc::new(AtomicBool::new(false)),
        agent_tx,
        agent,
        view: View::Main,
        diff_cycle_idx: 0,
        status_msg: None,
        scroll: 0,
        at_bottom: true,
        frame_count: 0,
        turn_start: None,
        tokens_this_turn: 0,
        cfg,
    };

    if let Some(id) = &app.active_model {
        app.transcript.push(Block::Note(
            NoteKind::Info,
            format!(
                "model: {id} ({} — `re probe` to check the server)",
                root.display()
            ),
        ));
    } else {
        app.transcript.push(Block::Note(
            NoteKind::Error,
            format!(
                "cannot resolve a model at {} — is llmster running? try `re probe`",
                app.server_url()
            ),
        ));
    }

    let mut term = ratatui::init();
    let res = run_loop(&mut term, &mut app).await;
    ratatui::restore();
    res
}

impl App {
    fn server_url(&self) -> String {
        self.cfg.server.url.clone()
    }
}

// ---------------------------------------------------------------------------
// Event loop
// ---------------------------------------------------------------------------

enum Action {
    Continue,
    Quit,
}

async fn run_loop(term: &mut DefaultTerminal, app: &mut App) -> Result<()> {
    let mut events = EventStream::new();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
    // Replace the startup placeholder sender with this long-lived pair.
    app.agent_tx = tx;

    loop {
        render::draw(term, app)?;
        // Recreated each iteration: a fired Sleep cannot be re-polled.
        let tick = tokio::time::sleep(std::time::Duration::from_millis(100));
        tokio::pin!(tick);
        tokio::select! {
            ev = events.next() => match ev {
                Some(Ok(Event::Key(k))) if k.kind == ratatui::crossterm::event::KeyEventKind::Press => {
                    if matches!(handle_key(app, k).await?, Action::Quit) {
                        break;
                    }
                }
                _ => {}
            },
            a = rx.recv() => match a {
                Some(ev) => apply_agent_event(app, ev),
                None => break, // all senders dropped — should not happen (app holds one)
            },
            // 10 Hz redraw while a turn runs: keeps the spinner and the tok/s
            // figure live between token events (e.g. during tool execution).
            _ = &mut tick, if app.generating => {
                app.frame_count += 1;
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Key handling
// ---------------------------------------------------------------------------

async fn handle_key(app: &mut App, k: KeyEvent) -> Result<Action> {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    match &app.view {
        View::Main => main_keys(app, k, ctrl).await,
        View::Settings(_) => settings_keys(app, k, ctrl),
        View::PromptEditor(_) => prompt_editor_keys(app, k),
        View::Diff(_) => diff_keys(app, k),
        View::Models(_) => models_keys(app, k).await,
        View::Help => {
            app.view = View::Main;
            Ok(Action::Continue)
        }
    }
}

fn is_printable(k: &KeyEvent) -> Option<char> {
    if k.modifiers.contains(KeyModifiers::CONTROL) || k.modifiers.contains(KeyModifiers::ALT) {
        return None;
    }
    match k.code {
        KeyCode::Char(c) if !c.is_control() => Some(c),
        _ => None,
    }
}

async fn main_keys(app: &mut App, k: KeyEvent, ctrl: bool) -> Result<Action> {
    // Global keys.
    if ctrl && matches!(k.code, KeyCode::Char('q')) {
        return Ok(Action::Quit);
    }

    // View switching on Ctrl combos so plain typing is never intercepted —
    // a message may start with any letter. (Ctrl+M is unavailable: every
    // terminal sends it as \r, which crossterm reports as Enter.)
    if ctrl {
        match k.code {
            KeyCode::Char('s') => open_settings(app),
            KeyCode::Char('l') => app.view = View::Models(ModelState::default()),
            KeyCode::Char('d') => open_next_diff(app),
            KeyCode::Char('h') => app.view = View::Help,
            _ => {}
        }
    }
    if k.code == KeyCode::Esc {
        if app.generating {
            app.cancel.store(true, Ordering::Relaxed);
            app.status_msg = Some(("cancelling…".into(), MsgKind::Info));
        }
        return Ok(Action::Continue);
    }

    // Enter (some terminals report it as \r).
    let is_enter = matches!(
        k.code,
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n')
    );
    if is_enter {
        send_turn(app).await;
        return Ok(Action::Continue);
    }

    // Ctrl+J: newline in the input.
    if ctrl && matches!(k.code, KeyCode::Char('j')) {
        app.input.insert_char('\n');
        return Ok(Action::Continue);
    }

    match k.code {
        KeyCode::Backspace => app.input.backspace(),
        KeyCode::Delete => app.input.delete_forward(),
        KeyCode::Left => app.input.move_left(),
        KeyCode::Right => app.input.move_right(),
        KeyCode::Up => app.input.move_up(),
        KeyCode::Down => app.input.move_down(),
        KeyCode::Home => app.input.home(),
        KeyCode::End => app.input.end(),
        KeyCode::PageUp => {
            if app.at_bottom {
                app.at_bottom = false;
            }
            app.scroll = app.scroll.saturating_sub(5);
        }
        KeyCode::PageDown => {
            app.scroll += 5;
            // render clamps to the bottom and re-pins when it reaches it.
        }
        _ => {}
    }

    if let Some(c) = is_printable(&k) {
        app.input.insert_char(c);
    }
    Ok(Action::Continue)
}

fn open_settings(app: &mut App) {
    let st = SettingsState {
        sel: 0,
        edits: [
            app.cfg.server.url.clone(),
            app.cfg.server.api_token.clone(),
            format!("{}", app.cfg.model.temperature),
            format!("{}", app.cfg.model.top_p),
            match app.cfg.model.top_k {
                Some(k) => k.to_string(),
                None => "off".into(),
            },
            app.cfg.model.max_tokens.to_string(),
            app.cfg.ui.theme.clone(),
        ],
    };
    app.view = View::Settings(st);
}

fn open_next_diff(app: &mut App) {
    let diffs: Vec<usize> = (0..app.transcript.len())
        .filter(|&i| matches!(&app.transcript[i], Block::Tool { diff: Some(_), .. }))
        .collect();
    if diffs.is_empty() {
        app.status_msg = Some(("no file edits to show".into(), MsgKind::Info));
        return;
    }
    let pos = app.diff_cycle_idx % diffs.len();
    app.diff_cycle_idx += 1;
    app.view = View::Diff(DiffState {
        block_idx: diffs[pos],
        scroll: 0,
    });
}

// ---------------------------------------------------------------------------
// Sending a turn
// ---------------------------------------------------------------------------

async fn send_turn(app: &mut App) {
    let text = app.input.text().trim().to_string();
    if text.is_empty() || app.generating {
        return;
    }

    // Resolve the model for this request (settings may have changed the server).
    let server = ServerClient::new(&app.cfg.server.url, &app.cfg.server.api_token);
    let model_id = match server.resolve_model(&app.cfg.model.name).await {
        Ok((id, _)) => id,
        Err(e) => {
            app.status_msg = Some((format!("model resolve failed: {e:#}"), MsgKind::Error));
            return;
        }
    };
    app.active_model = Some(model_id.clone());

    app.transcript.push(Block::User(text.clone()));
    app.input = Editor::default();
    app.generating = true;
    app.cancel.store(false, Ordering::Relaxed);
    app.at_bottom = true;
    app.status_msg = None;
    app.turn_start = Some(Instant::now());
    app.tokens_this_turn = 0;

    let history = std::mem::take(&mut app.history);
    let fallback_history = history.clone(); // only used if the agent task fails structurally
    let tx = app.agent_tx.clone();
    let cancel2 = app.cancel.clone();
    let agent = app.agent.clone();
    let cfg_snapshot = TurnConfig {
        model: model_id,
        params: SamplingParams {
            temperature: app.cfg.model.temperature,
            top_p: app.cfg.model.top_p,
            top_k: app.cfg.model.top_k,
            max_tokens: app.cfg.model.max_tokens,
        },
        // The renderer assumes the OUTPUT_FORMAT contract; append it to whatever prompt
        // is configured (default or user-written) so display stays well-formed.
        system_prompt: format!(
            "{}\n\n{}",
            app.cfg.system.prompt.trim_end(),
            crate::config::OUTPUT_FORMAT,
        ),
    };

    let tx_task = tx.clone(); // run_turn owns this; the outer tx sends Finished
    tokio::spawn(async move {
        match agent
            .run_turn(history, &text, &cfg_snapshot, tx_task, cancel2)
            .await
        {
            Ok((hist, usage)) => {
                let _ = tx.send(AgentEvent::Finished {
                    usage,
                    history: hist,
                });
            }
            Err(e) => {
                let _ = tx.send(AgentEvent::Note(NoteKind::Error, format!("{e:#}")));
                let _ = tx.send(AgentEvent::Finished {
                    usage: None,
                    history: fallback_history,
                });
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Agent events → transcript
// ---------------------------------------------------------------------------

fn diff_counts(diff_text: &str) -> (usize, usize) {
    let mut add = 0;
    let mut del = 0;
    for line in diff_text.lines() {
        if let Some(rest) = line.strip_prefix('+') {
            if !rest.starts_with('+') {
                add += 1;
            }
        } else if let Some(rest) = line.strip_prefix('-') {
            if !rest.starts_with('-') {
                del += 1;
            }
        }
    }
    (add, del)
}

fn apply_agent_event(app: &mut App, ev: AgentEvent) {
    match ev {
        AgentEvent::Token(t) => {
            // Each SSE delta is one streamed token (llmster streams per-token).
            app.tokens_this_turn += 1;
            if let Some(Block::Assistant { text }) = app.transcript.last_mut() {
                text.push_str(&t);
            } else {
                app.transcript.push(Block::Assistant { text: t });
            }
        }
        AgentEvent::Reasoning(t) => {
            // Not counted in tok/s: it is chain-of-thought, not the answer.
            if let Some(Block::Thinking { text }) = app.transcript.last_mut() {
                text.push_str(&t);
            } else {
                app.transcript.push(Block::Thinking { text: t });
            }
        }
        AgentEvent::ToolStart { name, args_preview } => {
            app.transcript.push(Block::Tool {
                name,
                args_preview,
                summary: String::new(),
                status: ToolStatus::Running,
                diff: None,
                diff_stats: None,
            });
        }
        AgentEvent::ToolDone { ok, summary, diff } => {
            let pos = (0..app.transcript.len())
                .rev()
                .find(|&i| {
                    matches!(
                        &app.transcript[i],
                        Block::Tool {
                            status: ToolStatus::Running,
                            ..
                        }
                    )
                })
                .unwrap_or_else(|| app.transcript.len().saturating_sub(1));
            if let Some(Block::Tool {
                status,
                summary: s,
                diff: d,
                diff_stats,
                ..
            }) = app.transcript.get_mut(pos)
            {
                *status = if ok {
                    ToolStatus::Success
                } else {
                    ToolStatus::Failed
                };
                *s = summary;
                *d = diff.clone();
                *diff_stats = diff.as_deref().map(diff_counts);
            }
        }
        AgentEvent::Note(kind, msg) => {
            app.transcript.push(Block::Note(kind, msg.clone()));
            if kind == NoteKind::Error {
                app.status_msg = Some((msg, MsgKind::Error));
            }
        }
        AgentEvent::Finished { usage, history } => {
            app.history = history;
            // Final turn-average throughput so tok/s stays visible after the turn.
            let rate = app.turn_start.and_then(|t0| {
                let secs = t0.elapsed().as_secs_f64();
                (secs > 0.0 && app.tokens_this_turn > 0)
                    .then(|| (app.tokens_this_turn as f64 / secs).round() as u64)
            });
            app.generating = false;
            app.turn_start = None;
            let mut parts: Vec<String> = Vec::new();
            if let Some((prompt, completion)) = usage {
                parts.push(format!("tokens: {prompt} in / {completion} out"));
            }
            if let Some(r) = rate {
                parts.push(format!("{r} tok/s"));
            }
            if !parts.is_empty() {
                app.status_msg = Some((parts.join(" · "), MsgKind::Info));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Settings view keys + save
// ---------------------------------------------------------------------------

pub const SETTINGS_FIELDS: [&str; 7] = [
    "server.url",
    "server.api_token",
    "model.temperature",
    "model.top_p",
    "model.top_k (off = none)",
    "model.max_tokens",
    "ui.theme (←/→ toggles)",
];

fn settings_keys(app: &mut App, k: KeyEvent, ctrl: bool) -> Result<Action> {
    if ctrl && matches!(k.code, KeyCode::Char('s')) {
        save_settings(app);
        return Ok(Action::Continue);
    }
    // Keys that switch views must run without holding a borrow of app.view.
    match k.code {
        KeyCode::Esc => {
            app.view = View::Main;
            return Ok(Action::Continue);
        }
        KeyCode::Enter if matches!(&app.view, View::Settings(s) if s.sel == 7) => {
            let editor = Editor {
                lines: app
                    .cfg
                    .system
                    .prompt
                    .split('\n')
                    .map(|s| s.to_string())
                    .collect(),
                ..Editor::default()
            };
            app.view = View::PromptEditor(PromptEditState {
                editor,
                scroll_row: 0,
            });
            return Ok(Action::Continue);
        }
        _ => {}
    }
    let View::Settings(st) = &mut app.view else {
        return Ok(Action::Continue);
    };
    match k.code {
        KeyCode::Up => {
            st.sel = st.sel.saturating_sub(1);
        }
        KeyCode::Down => {
            st.sel = (st.sel + 1).min(7); // 7 = prompt row
        }
        KeyCode::Left if st.sel == 6 => {
            st.edits[6] = if st.edits[6] == "dark" {
                "light".into()
            } else {
                "dark".into()
            };
        }
        KeyCode::Right if st.sel == 6 => {
            st.edits[6] = if st.edits[6] == "dark" {
                "light".into()
            } else {
                "dark".into()
            };
        }
        KeyCode::Backspace if st.sel < 7 => {
            st.edits[st.sel].pop();
        }
        _ => {}
    }
    // Arrows navigate; every other printable goes into the field, so values
    // containing j or k (tokens, URLs) can be typed.
    if let Some(c) = is_printable(&k) {
        if st.sel < 7 {
            st.edits[st.sel].push(c);
        }
    }
    Ok(Action::Continue)
}

fn save_settings(app: &mut App) {
    let View::Settings(st) = &app.view else {
        return;
    };
    let e = &st.edits;
    let mut fail = |field: &str, why: String| {
        app.status_msg = Some((format!("{field}: {why}"), MsgKind::Error));
    };

    let url = e[0].trim().to_string();
    if url.is_empty() {
        return fail("server.url", "empty".into());
    }
    let temperature: f32 = match e[2].parse() {
        Ok(v) => v,
        Err(_) => return fail("model.temperature", "not a number".into()),
    };
    let top_p: f32 = match e[3].parse() {
        Ok(v) => v,
        Err(_) => return fail("model.top_p", "not a number".into()),
    };
    let top_k: Option<i64> = match e[4].trim().to_lowercase().as_str() {
        "" | "off" | "null" => None,
        s => match s.parse() {
            Ok(v) => Some(v),
            Err(_) => return fail("model.top_k", "number or `off`".into()),
        },
    };
    let max_tokens: u32 = match e[5].parse() {
        Ok(v) => v,
        Err(_) => return fail("model.max_tokens", "not a number".into()),
    };
    let theme = e[6].trim().to_lowercase();
    if theme != "dark" && theme != "light" {
        return fail("ui.theme", "`dark` or `light`".into());
    }

    app.cfg.server.url = url;
    app.cfg.server.api_token = e[1].clone();
    app.cfg.model.temperature = temperature;
    app.cfg.model.top_p = top_p;
    app.cfg.model.top_k = top_k;
    app.cfg.model.max_tokens = max_tokens;
    app.cfg.ui.theme = theme;

    match Config::save(&app.cfg_path, &app.cfg) {
        Ok(()) => app.status_msg = Some(("settings saved".into(), MsgKind::Info)),
        Err(err) => app.status_msg = Some((format!("save failed: {err:#}"), MsgKind::Error)),
    }
}

// ---------------------------------------------------------------------------
// Prompt editor keys
// ---------------------------------------------------------------------------

fn prompt_editor_keys(app: &mut App, k: KeyEvent) -> Result<Action> {
    if matches!(k.code, KeyCode::Esc) {
        let text = match &app.view {
            View::PromptEditor(st) => st.editor.text(),
            _ => String::new(),
        };
        app.cfg.system.prompt = text;
        app.view = View::Settings(SettingsState {
            sel: 8,
            edits: std::array::from_fn(|_| String::new()),
        });
        return Ok(Action::Continue);
    }
    let View::PromptEditor(st) = &mut app.view else {
        return Ok(Action::Continue);
    };
    match k.code {
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
            st.editor.insert_char('\n');
        }
        KeyCode::Backspace => st.editor.backspace(),
        KeyCode::Delete => st.editor.delete_forward(),
        KeyCode::Left => st.editor.move_left(),
        KeyCode::Right => st.editor.move_right(),
        KeyCode::Home => st.editor.home(),
        KeyCode::End => st.editor.end(),
        KeyCode::Up => {
            st.editor.move_up();
            if st.scroll_row > 0 {
                st.scroll_row -= 1;
            }
        }
        KeyCode::Down => {
            st.editor.move_down();
            st.scroll_row += 1;
        }
        _ => {}
    }
    if let Some(c) = is_printable(&k) {
        st.editor.insert_char(c);
    }
    Ok(Action::Continue)
}

// ---------------------------------------------------------------------------
// Diff viewer keys
// ---------------------------------------------------------------------------

fn diff_keys(app: &mut App, k: KeyEvent) -> Result<Action> {
    let View::Diff(st) = &mut app.view else {
        return Ok(Action::Continue);
    };
    match k.code {
        KeyCode::Esc | KeyCode::Char('q') => app.view = View::Main,
        KeyCode::Up => st.scroll = st.scroll.saturating_sub(1),
        KeyCode::Down => st.scroll += 1,
        KeyCode::PageUp => st.scroll = st.scroll.saturating_sub(20),
        KeyCode::PageDown | KeyCode::Char(' ') => st.scroll += 20,
        _ => {}
    }
    Ok(Action::Continue)
}

// ---------------------------------------------------------------------------
// Models view keys
// ---------------------------------------------------------------------------

async fn models_keys(app: &mut App, k: KeyEvent) -> Result<Action> {
    let no_ctrl = !k.modifiers.contains(KeyModifiers::CONTROL);
    match k.code {
        KeyCode::Esc => app.view = View::Main,
        KeyCode::Up | KeyCode::Char('k') if no_ctrl => {
            if let View::Models(st) = &mut app.view {
                st.sel = st.sel.saturating_sub(1);
            }
        }
        KeyCode::Down | KeyCode::Char('j') if no_ctrl => {
            let max_sel = app.models.len().saturating_sub(1);
            if let View::Models(st) = &mut app.view {
                st.sel = (st.sel + 1).min(max_sel);
            }
        }
        KeyCode::Enter => {
            let sel = match &app.view {
                View::Models(st) => st.sel,
                _ => 0,
            };
            if let Some(m) = app.models.get(sel) {
                app.cfg.model.name = m.id.clone();
                match Config::save(&app.cfg_path, &app.cfg) {
                    Ok(()) => {
                        app.status_msg = Some((format!("pinned model {}", m.id), MsgKind::Info))
                    }
                    Err(e) => {
                        app.status_msg = Some((format!("save failed: {e:#}"), MsgKind::Error))
                    }
                }
            }
        }
        KeyCode::Char('a') if !k.modifiers.contains(KeyModifiers::CONTROL) => {
            app.cfg.model.name = String::new();
            match Config::save(&app.cfg_path, &app.cfg) {
                Ok(()) => app.status_msg = Some(("auto-detect enabled".into(), MsgKind::Info)),
                Err(e) => app.status_msg = Some((format!("save failed: {e:#}"), MsgKind::Error)),
            }
        }
        KeyCode::Char('r') if !k.modifiers.contains(KeyModifiers::CONTROL) => {
            let server = ServerClient::new(&app.cfg.server.url, &app.cfg.server.api_token);
            match server.list_models().await {
                Ok(list) => app.models = list,
                Err(e) => app.status_msg = Some((format!("refresh failed: {e:#}"), MsgKind::Error)),
            }
            if let Ok((id, _)) = server.resolve_model(&app.cfg.model.name).await {
                app.active_model = Some(id);
            }
        }
        _ => {}
    }
    Ok(Action::Continue)
}

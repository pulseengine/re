//! Library surface of `re`: the modules the binary is built from, exposed so
//! integration tests (`tests/`) can drive them directly.

pub mod agent;
pub mod config;
pub mod copilot;
pub mod diff;
pub mod llmster;
pub mod lsp;
pub mod mcp;
pub mod openai;
pub mod project_notes;
pub mod session;
pub mod tools;
pub mod tui;

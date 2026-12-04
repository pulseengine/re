//! Color palettes and style helpers for both themes.

use ratatui::style::{Color, Modifier, Style};

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub bg: Color,
    pub fg: Color,
    pub muted: Color,
    pub border: Color,
    pub accent: Color,
    pub user: Color,
    pub success: Color,
    pub error: Color,
    pub warning: Color,
    pub info: Color,
}

impl Theme {
    /// `dark` (default): transparent background, bright foregrounds.
    /// `light`: painted white background with dark text.
    pub fn by_name(name: &str) -> Self {
        match name {
            "light" => Self {
                bg: Color::White,
                fg: Color::Rgb(30, 30, 30),
                muted: Color::Rgb(120, 120, 120),
                border: Color::Rgb(170, 170, 170),
                accent: Color::Rgb(0, 90, 200),
                user: Color::Rgb(140, 60, 0),
                success: Color::Rgb(0, 130, 50),
                error: Color::Rgb(200, 30, 30),
                warning: Color::Rgb(170, 110, 0),
                info: Color::Rgb(40, 90, 160),
            },
            _ => Self {
                bg: Color::Reset,
                fg: Color::Gray,
                muted: Color::DarkGray,
                border: Color::DarkGray,
                accent: Color::Cyan,
                user: Color::Yellow,
                success: Color::Green,
                error: Color::Red,
                warning: Color::Rgb(230, 160, 40),
                info: Color::Blue,
            },
        }
    }

    pub fn base(&self) -> Style {
        Style::default().fg(self.fg).bg(self.bg)
    }

    pub fn muted_style(&self) -> Style {
        self.base().fg(self.muted)
    }

    /// Chain-of-thought: dimmer than body text, italic — the convention used by
    /// Claude Code / Crush for reasoning blocks.
    pub fn thinking_style(&self) -> Style {
        self.base().fg(self.muted).add_modifier(Modifier::ITALIC)
    }

    pub fn accent_style(&self) -> Style {
        self.base().fg(self.accent)
    }

    pub fn border_style(&self) -> Style {
        Style::default().fg(self.border).bg(self.bg)
    }
}

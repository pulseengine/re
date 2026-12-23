//! The user's terminal around a session: how it was before, and one key for an answer.

use std::io::{IsTerminal, Write};

use anyhow::Result;

/// The terminal's settings before the session. A session that is ended from outside has no
/// chance to put them back.
pub struct Before {
    #[cfg(unix)]
    settings: Option<libc::termios>,
}

impl Before {
    pub fn save() -> Self {
        Self {
            #[cfg(unix)]
            settings: settings(),
        }
    }

    /// Put the settings back and leave the text interface's screen.
    pub fn restore(&self) {
        #[cfg(unix)]
        if let Some(s) = &self.settings {
            // SAFETY: plain calls; `s` is what tcgetattr filled in. SIGTTOU would stop this process
            // if the session had taken the terminal's foreground.
            unsafe {
                let was = libc::signal(libc::SIGTTOU, libc::SIG_IGN);
                libc::tcsetattr(0, libc::TCSANOW, s);
                libc::signal(libc::SIGTTOU, was);
            }
        }
        let mut out = std::io::stdout();
        if out.is_terminal() {
            use crossterm::{cursor, event, execute, terminal};
            let _ = execute!(
                out,
                event::DisableMouseCapture,
                event::DisableBracketedPaste,
                terminal::LeaveAlternateScreen,
                cursor::Show
            );
        }
    }
}

#[cfg(unix)]
fn settings() -> Option<libc::termios> {
    // SAFETY: an all-zero termios is a valid value, and the pointer is valid for the call.
    unsafe {
        let mut s: libc::termios = std::mem::zeroed();
        (libc::tcgetattr(0, &mut s) == 0).then_some(s)
    }
}

/// Print, unless there is no terminal any more.
pub fn say(text: &str) {
    let _ = writeln!(std::io::stdout(), "{text}");
}

/// Ask, and take one key for the answer.
pub fn agreed(question: &str) -> Result<bool> {
    let mut out = std::io::stdout();
    write!(out, "{question}")?;
    out.flush()?;
    let mut input = std::io::stdin().lock();
    let terminal = input.is_terminal();
    if terminal {
        crossterm::terminal::enable_raw_mode()?;
    }
    let yes = super::hosted::yes(&mut input);
    if terminal {
        crossterm::terminal::disable_raw_mode()?;
    }
    writeln!(out)?;
    yes
}

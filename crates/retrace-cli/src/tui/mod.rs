pub mod app;
pub mod ui;

use std::io::{self, IsTerminal};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use crossterm::event::{self, Event};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use retrace_core::RetraceEngine;

use crate::tui::app::App;

const EVENT_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Drop guard that restores raw mode and leaves the alternate screen even on panic or early error.
struct TuiGuard {
    active: Arc<AtomicBool>,
}

impl TuiGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode().context("failed to enable raw mode for TUI")?;
        if let Err(err) = execute!(io::stdout(), EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(err).context("failed to enter alternate screen");
        }

        let active = Arc::new(AtomicBool::new(true));
        let hook_flag = Arc::clone(&active);
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if hook_flag.swap(false, Ordering::SeqCst) {
                let _ = disable_raw_mode();
                let _ = execute!(io::stdout(), LeaveAlternateScreen);
            }
            prev_hook(info);
        }));

        Ok(Self { active })
    }
}

impl Drop for TuiGuard {
    fn drop(&mut self) {
        if self.active.swap(false, Ordering::SeqCst) {
            let _ = disable_raw_mode();
            let _ = execute!(io::stdout(), LeaveAlternateScreen);
        }
    }
}

pub fn run_tui(engine: RetraceEngine) -> Result<()> {
    if !io::stdout().is_terminal() {
        bail!("`rtr tui` requires an interactive TTY on stdout.");
    }

    let _guard = TuiGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend).context("failed to initialize ratatui terminal")?;
    let mut app = App::new(engine)?;

    while !app.should_quit {
        terminal.draw(|frame| ui::draw(frame, &app))?;
        if event::poll(EVENT_POLL_INTERVAL)?
            && let Event::Key(key) = event::read()?
        {
            app.handle_key(key)?;
        }
    }

    Ok(())
}

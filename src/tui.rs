//! Terminal lifecycle: raw mode, alternate screen, bracketed paste, focus
//! events and (on request) mouse capture on stdout, restored on drop *and*
//! on panic.

use std::io::{self, Stdout, Write};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::cursor::{Hide, Show};
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Position, Rect};

/// Whether the terminal is currently in TUI mode (consulted by the panic
/// hook so a panic outside the TUI does not emit escape sequences).
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// The concrete terminal type used by the TUI.
pub type Term = Terminal<CrosstermBackend<Stdout>>;

/// RAII guard owning the terminal. While it is alive the terminal is in
/// TUI mode (unless [suspended](Tui::suspend)); dropping it restores the
/// terminal.
#[derive(Debug)]
pub struct Tui {
    terminal: Term,
    active: bool,
    /// Mouse capture is wanted (kept across suspend and resume).
    mouse: bool,
}

impl Tui {
    /// Install the panic hook (once per process) and enter TUI mode.
    pub fn new() -> io::Result<Self> {
        install_panic_hook();
        let terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
        let mut tui = Self {
            terminal,
            active: false,
            mouse: false,
        };
        tui.resume()?;
        Ok(tui)
    }

    /// The underlying ratatui terminal (for drawing).
    pub fn terminal(&mut self) -> &mut Term {
        &mut self.terminal
    }

    /// Turn mouse capture on or off. While it is on the terminal's own
    /// text selection needs a modifier key, so it is only on where the UI
    /// uses the mouse.
    pub fn set_mouse(&mut self, on: bool) -> io::Result<()> {
        if self.mouse != on {
            self.mouse = on;
            if self.active {
                if on {
                    execute!(io::stdout(), EnableMouseCapture)?;
                } else {
                    execute!(io::stdout(), DisableMouseCapture)?;
                }
            }
        }
        Ok(())
    }

    /// Leave TUI mode so a child process can use the terminal normally.
    /// No-op if already suspended.
    pub fn suspend(&mut self) -> io::Result<()> {
        if self.active {
            self.active = false;
            restore()?;
        }
        Ok(())
    }

    /// (Re-)enter TUI mode and clear the screen so the next draw repaints
    /// everything. No-op if already active.
    pub fn resume(&mut self) -> io::Result<()> {
        if !self.active {
            enter()?;
            self.active = true;
            if self.mouse {
                execute!(io::stdout(), EnableMouseCapture)?;
            }
            // `Terminal::clear` would query the cursor position (DSR), which
            // fails on terminals that never answer it. `resize` clears the
            // screen and resets the back buffer without that round trip.
            let area = Rect::from((Position::ORIGIN, self.terminal.size()?));
            self.terminal.resize(area)?;
        }
        Ok(())
    }

    /// Run `f` with the terminal restored, then re-enter TUI mode and
    /// repaint. `f`'s own outcome is returned untouched inside `Ok`.
    pub fn run_suspended<T>(&mut self, f: impl FnOnce() -> T) -> io::Result<T> {
        self.suspend()?;
        let out = f();
        self.resume()?;
        Ok(out)
    }
}

impl Drop for Tui {
    fn drop(&mut self) {
        if self.active {
            // Nothing sensible can be done about a failure while dropping.
            let _ = restore();
        }
    }
}

/// Enter TUI mode on stdout.
fn enter() -> io::Result<()> {
    enable_raw_mode()?;
    ACTIVE.store(true, Ordering::SeqCst);
    let mut out = io::stdout();
    execute!(
        out,
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableFocusChange,
        Hide
    )
}

/// Undo everything [`enter`] did. Every step is attempted even if an
/// earlier one fails; the first error is returned.
pub fn restore() -> io::Result<()> {
    ACTIVE.store(false, Ordering::SeqCst);
    let mut out = io::stdout();
    let steps = [
        execute!(out, DisableMouseCapture),
        execute!(out, DisableFocusChange),
        execute!(out, DisableBracketedPaste),
        execute!(out, LeaveAlternateScreen),
        execute!(out, Show),
        disable_raw_mode(),
        out.flush(),
    ];
    steps.into_iter().collect()
}

/// Chain a panic hook that restores the terminal before the previous hook
/// prints the panic message. Idempotent.
pub fn install_panic_hook() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if ACTIVE.load(Ordering::SeqCst) {
                let _ = restore();
            }
            previous(info);
        }));
    });
}

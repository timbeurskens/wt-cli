//! Colour palette and shared styles.
//!
//! Only ANSI named colours plus modifiers are used so the UI follows the
//! user's terminal theme and stays readable on both dark and light
//! backgrounds.

use ratatui::style::{Color, Modifier, Style};

use crate::app::ToastLevel;
use crate::claude::RunState;
use crate::github::{Checks, PrState};
use crate::meta::WorkState;

/// Primary accent (titles, focused borders, key hints).
pub const ACCENT: Color = Color::Cyan;

/// Glyph marking a Claude run (finished runs; running ones spin).
pub const CLAUDE_GLYPH: &str = "✻";

/// Braille spinner frames, advanced once per tick.
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Spinner frame for the given tick counter.
pub fn spinner(tick: u64) -> &'static str {
    // `tick % len` is always < len, so the index is in bounds.
    SPINNER[(tick % SPINNER.len() as u64) as usize]
}

/// Foreground colour of a workflow state.
pub fn state_color(state: WorkState) -> Color {
    match state {
        WorkState::Active => Color::Green,
        WorkState::Review => Color::Cyan,
        WorkState::Blocked => Color::Red,
        WorkState::Planned => Color::Blue,
        WorkState::Paused => Color::Yellow,
        WorkState::Done => Color::DarkGray,
    }
}

/// Style for a state icon / label.
pub fn state(state: WorkState) -> Style {
    let style = Style::new().fg(state_color(state));
    if state == WorkState::Done {
        style
    } else {
        style.add_modifier(Modifier::BOLD)
    }
}

/// Plain bold text.
pub fn bold() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}

/// De-emphasised secondary text.
pub fn dim() -> Style {
    Style::new().fg(Color::DarkGray)
}

/// Field labels in the detail pane and forms.
pub fn label() -> Style {
    Style::new().fg(Color::DarkGray)
}

/// Section headings.
pub fn heading() -> Style {
    Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)
}

/// Application title in the header.
pub fn title() -> Style {
    Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)
}

/// Unfocused pane / popup border.
pub fn border() -> Style {
    Style::new().fg(Color::DarkGray)
}

/// Focused pane / popup border.
pub fn border_focus() -> Style {
    Style::new().fg(ACCENT)
}

/// Selected list row.
pub fn selected() -> Style {
    Style::new().add_modifier(Modifier::BOLD | Modifier::REVERSED)
}

/// Highlight for fuzzy-matched characters.
pub fn matched() -> Style {
    Style::new()
        .fg(Color::Yellow)
        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
}

/// Keys in hint lines.
pub fn key() -> Style {
    Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)
}

/// Staged changes count.
pub fn staged() -> Style {
    Style::new().fg(Color::Green)
}

/// Modified (unstaged) changes count.
pub fn modified() -> Style {
    Style::new().fg(Color::Yellow)
}

/// Untracked files count.
pub fn untracked() -> Style {
    Style::new().fg(Color::Magenta)
}

/// Conflicts, failures and errors.
pub fn error() -> Style {
    Style::new().fg(Color::Red).add_modifier(Modifier::BOLD)
}

/// Warnings (dirty worktree on remove, …).
pub fn warning() -> Style {
    Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)
}

/// Clean working tree / success marks.
pub fn clean() -> Style {
    Style::new().fg(Color::Green)
}

/// Commits ahead of upstream.
pub fn ahead() -> Style {
    Style::new().fg(Color::Cyan)
}

/// Commits behind upstream.
pub fn behind() -> Style {
    Style::new().fg(Color::Magenta)
}

/// Pin marker.
pub fn pin() -> Style {
    Style::new().fg(Color::Yellow)
}

/// Tag chips.
pub fn tag() -> Style {
    Style::new().fg(Color::Magenta)
}

/// Links / URLs.
pub fn link() -> Style {
    Style::new()
        .fg(Color::Blue)
        .add_modifier(Modifier::UNDERLINED)
}

/// Branch names.
pub fn branch() -> Style {
    Style::new().fg(Color::Magenta).add_modifier(Modifier::BOLD)
}

/// Abbreviated commit shas.
pub fn sha() -> Style {
    Style::new().fg(Color::Yellow)
}

/// Focused form label.
pub fn focus_label() -> Style {
    Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)
}

/// Focused form input value.
pub fn focus_input() -> Style {
    Style::new().add_modifier(Modifier::UNDERLINED)
}

/// Claude run status by state.
pub fn claude(state: RunState) -> Style {
    match state {
        RunState::Running => Style::new().fg(ACCENT).add_modifier(Modifier::BOLD),
        RunState::Succeeded => toast(ToastLevel::Success),
        RunState::Failed | RunState::Interrupted => error(),
        RunState::Stopped => warning(),
    }
}

/// Glyph of a Claude run: the spinner frame of `tick` while running,
/// [`CLAUDE_GLYPH`] once finished.
pub fn claude_glyph(state: RunState, tick: u64) -> &'static str {
    if state == RunState::Running {
        spinner(tick)
    } else {
        CLAUDE_GLYPH
    }
}

/// Toast text by severity.
pub fn toast(level: ToastLevel) -> Style {
    match level {
        ToastLevel::Info => Style::new().fg(ACCENT),
        ToastLevel::Success => Style::new().fg(Color::Green).add_modifier(Modifier::BOLD),
        ToastLevel::Error => error(),
    }
}

/// Toast icon by severity.
pub fn toast_icon(level: ToastLevel) -> &'static str {
    match level {
        ToastLevel::Info => "ℹ",
        ToastLevel::Success => "✓",
        ToastLevel::Error => "✗",
    }
}

/// Pull request number / state by PR state.
pub fn pr(state: PrState) -> Style {
    match state {
        PrState::Open => Style::new().fg(Color::Green),
        PrState::Draft => dim(),
        PrState::Merged => Style::new().fg(Color::Magenta),
        PrState::Closed => Style::new().fg(Color::Red),
    }
}

/// CI checks glyph (empty without checks).
pub fn checks_glyph(checks: Checks) -> &'static str {
    match checks {
        Checks::None => "",
        Checks::Pending => "●",
        Checks::Passing => "✓",
        Checks::Failing => "✗",
    }
}

/// CI checks colour.
pub fn checks(checks: Checks) -> Style {
    match checks {
        Checks::None => dim(),
        Checks::Pending => warning(),
        Checks::Passing => clean(),
        Checks::Failing => error(),
    }
}

/// Style of one line of a unified diff.
pub fn diff_line(line: &str) -> Style {
    if line.starts_with("diff --git") {
        heading()
    } else if line.starts_with("+++") || line.starts_with("---") || line.starts_with("index ") {
        dim()
    } else if line.starts_with("@@") {
        Style::new().fg(ACCENT)
    } else if line.starts_with('+') {
        Style::new().fg(Color::Green)
    } else if line.starts_with('-') {
        Style::new().fg(Color::Red)
    } else {
        Style::new()
    }
}

/// Style for a porcelain status letter (`M`, `A`, `D`, `?`, `U`, …).
/// `index` selects the index (staged) column semantics.
pub fn status_letter(letter: char, index: bool) -> Style {
    match letter {
        '?' => untracked(),
        'U' => error(),
        '.' | ' ' => dim(),
        'D' => Style::new().fg(Color::Red),
        _ if index => staged(),
        _ => modified(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spinner_cycles() {
        assert_eq!(spinner(0), spinner(10));
        assert_ne!(spinner(0), spinner(1));
        assert_eq!(spinner(u64::MAX), SPINNER[(u64::MAX % 10) as usize]);
    }

    #[test]
    fn every_state_has_distinct_colour() {
        let colours: Vec<Color> = WorkState::ALL.iter().map(|s| state_color(*s)).collect();
        for (i, a) in colours.iter().enumerate() {
            for b in &colours[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    #[test]
    fn status_letters() {
        assert_eq!(status_letter('?', true), untracked());
        assert_eq!(status_letter('U', false), error());
        assert_eq!(status_letter('M', true), staged());
        assert_eq!(status_letter('M', false), modified());
        assert_eq!(status_letter('.', false), dim());
    }
}

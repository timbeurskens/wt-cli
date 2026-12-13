//! Colour palette and shared styles.
//!
//! Render code asks for *roles* (accent, muted, branch, …) and never for raw
//! colours. A [`Theme`] chosen once at startup maps the roles onto the
//! Catppuccin palette in truecolor terminals, onto ANSI named colours
//! elsewhere, or onto modifiers only under `NO_COLOR`.

use std::sync::OnceLock;

use catppuccin::{FlavorColors, PALETTE};
use ratatui::style::{Color, Modifier, Style};

use crate::app::ToastLevel;
use crate::claude::RunState;
use crate::config::ThemeChoice;
use crate::github::{Checks, PrState};
use crate::meta::WorkState;

/// How the TUI is coloured.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Theme {
    /// Catppuccin Mocha, for dark terminal backgrounds.
    Dark,
    /// Catppuccin Latte, for light terminal backgrounds.
    Light,
    /// The 16 ANSI named colours, following the terminal's own theme.
    #[default]
    Ansi,
    /// No colours, only modifiers (`NO_COLOR`).
    Mono,
}

impl Theme {
    /// Pick the theme for a terminal. `no_color` wins over everything;
    /// `auto` uses the palette only in `truecolor` terminals and asks
    /// `is_dark` (the terminal's background, `None` if unknown → dark).
    pub fn resolve(
        choice: ThemeChoice,
        no_color: bool,
        truecolor: bool,
        is_dark: impl FnOnce() -> Option<bool>,
    ) -> Self {
        let palette = |dark| if dark { Self::Dark } else { Self::Light };
        match choice {
            _ if no_color => Self::Mono,
            ThemeChoice::Dark => Self::Dark,
            ThemeChoice::Light => Self::Light,
            ThemeChoice::Auto if truecolor => palette(is_dark().unwrap_or(true)),
            ThemeChoice::Auto | ThemeChoice::Ansi => Self::Ansi,
        }
    }

    fn flavor(self) -> Option<&'static FlavorColors> {
        match self {
            Self::Dark => Some(&PALETTE.mocha.colors),
            Self::Light => Some(&PALETTE.latte.colors),
            Self::Ansi | Self::Mono => None,
        }
    }
}

static THEME: OnceLock<Theme> = OnceLock::new();

/// Set the process-wide theme; only the first call has an effect.
pub fn set(theme: Theme) {
    let _ = THEME.set(theme);
}

#[cfg(test)]
thread_local! {
    static OVERRIDE: std::cell::Cell<Option<Theme>> = const { std::cell::Cell::new(None) };
}

/// Run `f` with `theme` in effect on this thread (tests only).
#[cfg(test)]
pub(crate) fn with_theme<R>(theme: Theme, f: impl FnOnce() -> R) -> R {
    let previous = OVERRIDE.replace(Some(theme));
    let out = f();
    OVERRIDE.set(previous);
    out
}

fn current() -> Theme {
    #[cfg(test)]
    if let Some(theme) = OVERRIDE.get() {
        return theme;
    }
    THEME.get().copied().unwrap_or_default()
}

/// Share of the line colour in the background of added / removed diff lines.
const DIFF_TINT: u16 = 15;

/// What a colour is used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Accent,
    Muted,
    Label,
    Link,
    Match,
    Branch,
    Tag,
    Sha,
    Pin,
    Success,
    Warning,
    Error,
    Ahead,
    Behind,
    Untracked,
    Review,
    Planned,
    Merged,
    /// Text on a pill.
    Base,
}

impl Role {
    fn ansi(self) -> Color {
        match self {
            Self::Accent | Self::Ahead | Self::Review => Color::Cyan,
            Self::Muted | Self::Label => Color::DarkGray,
            Self::Link | Self::Planned => Color::Blue,
            Self::Match | Self::Sha | Self::Pin | Self::Warning => Color::Yellow,
            Self::Branch | Self::Tag | Self::Behind | Self::Untracked | Self::Merged => {
                Color::Magenta
            }
            Self::Success => Color::Green,
            Self::Error => Color::Red,
            Self::Base => Color::Reset,
        }
    }

    fn rgb(self, c: &FlavorColors) -> Color {
        let color = match self {
            Self::Accent => c.lavender,
            Self::Muted => c.overlay1,
            Self::Label => c.subtext0,
            Self::Link | Self::Planned => c.blue,
            Self::Match | Self::Pin | Self::Warning => c.yellow,
            Self::Branch | Self::Untracked | Self::Merged => c.mauve,
            Self::Tag => c.pink,
            Self::Sha => c.peach,
            Self::Success => c.green,
            Self::Error => c.red,
            Self::Ahead => c.teal,
            Self::Behind => c.maroon,
            Self::Review => c.sapphire,
            Self::Base => c.base,
        };
        Color::Rgb(color.rgb.r, color.rgb.g, color.rgb.b)
    }
}

/// Foreground style of `role` in the current theme. Without colours the
/// muted roles fall back to the dim modifier so they still recede.
fn fg(role: Role) -> Style {
    let theme = current();
    match theme.flavor() {
        Some(colors) => Style::new().fg(role.rgb(colors)),
        None if theme == Theme::Mono => match role {
            Role::Muted | Role::Label => Style::new().add_modifier(Modifier::DIM),
            _ => Style::new(),
        },
        None => Style::new().fg(role.ansi()),
    }
}

/// Background of a surface (`mantle`: header and footer bars, popups) or
/// a raised element on it (`surface0`: chips, the selected row, fields).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Surface {
    Bar,
    Raised,
}

/// `style` on the given surface; a no-op without the palette, since the
/// terminal's own background is never painted.
fn on(surface: Surface, style: Style) -> Style {
    match current().flavor() {
        Some(c) => {
            let bg = match surface {
                Surface::Bar => c.mantle,
                Surface::Raised => c.surface0,
            };
            style.bg(Color::Rgb(bg.rgb.r, bg.rgb.g, bg.rgb.b))
        }
        None => style,
    }
}

/// Whether surfaces are tinted (truecolor themes). Without tints, padding
/// meant to show a background is left out so plain text stays compact.
pub fn tinted() -> bool {
    current().flavor().is_some()
}

/// Solid label in `role`'s colour (`base` text on it); reversed without the
/// palette.
fn pill(role: Role) -> Style {
    match current().flavor() {
        Some(c) => Style::new()
            .fg(Role::Base.rgb(c))
            .bg(role.rgb(c))
            .add_modifier(Modifier::BOLD),
        None => fg(role).add_modifier(Modifier::BOLD | Modifier::REVERSED),
    }
}

/// Header and footer bars.
pub fn bar() -> Style {
    on(Surface::Bar, Style::new())
}

/// Title pill: the ` wt ` logo in the header and popup titles.
pub fn title_pill() -> Style {
    pill(Role::Accent)
}

/// Patched over everything behind an open popup so the popup stands out.
pub fn backdrop() -> Style {
    Style::new().add_modifier(Modifier::DIM)
}

/// Popup body.
pub fn popup() -> Style {
    on(Surface::Bar, Style::new())
}

/// Background of a form's input field (tinted themes only).
pub fn field() -> Style {
    on(Surface::Raised, Style::new())
}

/// Text in a form input: underlined when focused without tinted fields,
/// whose background already marks them.
pub fn input_text(focused: bool) -> Style {
    if focused && !tinted() {
        Style::new().add_modifier(Modifier::UNDERLINED)
    } else {
        Style::new()
    }
}

/// Body of a callout (a warning or error block in a popup).
pub fn callout() -> Style {
    on(Surface::Raised, Style::new())
}

/// Workflow state pill (` ● review `).
pub fn state_pill(state: WorkState) -> Style {
    pill(state_role(state))
}

/// Key chip in hint lines.
pub fn key_chip() -> Style {
    on(Surface::Raised, key())
}

/// Tag chip.
pub fn tag_chip() -> Style {
    on(Surface::Raised, tag())
}

/// Selected list row (both lines of a card).
pub fn row_selected() -> Style {
    on(Surface::Raised, Style::new())
}

/// The `▌` bar in front of the selected row; muted when its pane is not
/// focused.
pub fn selection_bar(focused: bool) -> Style {
    if focused { fg(Role::Accent) } else { dim() }
}

/// Title of a pane: accent when focused, muted otherwise.
pub fn pane_title(focused: bool) -> Style {
    if focused {
        heading()
    } else {
        dim().add_modifier(Modifier::BOLD)
    }
}

/// Toast: a pill tinted by its level; icon + coloured text without the
/// palette.
pub fn toast_pill(level: ToastLevel) -> Style {
    if tinted() {
        pill(match level {
            ToastLevel::Info => Role::Accent,
            ToastLevel::Success => Role::Success,
            ToastLevel::Error => Role::Error,
        })
    } else {
        toast(level)
    }
}

/// Glyph marking a Claude run (finished runs; running ones spin).
pub const CLAUDE_GLYPH: &str = "✻";

/// Braille spinner frames, advanced once per tick.
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Spinner frame for the given tick counter.
pub fn spinner(tick: u64) -> &'static str {
    // `tick % len` is always < len, so the index is in bounds.
    SPINNER[(tick % SPINNER.len() as u64) as usize]
}

fn state_role(state: WorkState) -> Role {
    match state {
        WorkState::Active => Role::Success,
        WorkState::Review => Role::Review,
        WorkState::Blocked => Role::Error,
        WorkState::Planned => Role::Planned,
        WorkState::Paused => Role::Warning,
        WorkState::Done => Role::Muted,
    }
}

/// Style for a state icon / label.
pub fn state(state: WorkState) -> Style {
    let style = fg(state_role(state));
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
    fg(Role::Muted)
}

/// Field labels in the detail pane and forms.
pub fn label() -> Style {
    fg(Role::Label)
}

/// Section headings.
pub fn heading() -> Style {
    fg(Role::Accent).add_modifier(Modifier::BOLD)
}

/// Unfocused pane / popup border.
pub fn border() -> Style {
    fg(Role::Muted)
}

/// Focused pane / popup border.
pub fn border_focus() -> Style {
    fg(Role::Accent)
}

/// Highlight for fuzzy-matched characters.
pub fn matched() -> Style {
    fg(Role::Match).add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
}

/// Keys in hint lines.
pub fn key() -> Style {
    fg(Role::Accent).add_modifier(Modifier::BOLD)
}

/// Staged changes count.
pub fn staged() -> Style {
    fg(Role::Success)
}

/// Modified (unstaged) changes count.
pub fn modified() -> Style {
    fg(Role::Warning)
}

/// Untracked files count.
pub fn untracked() -> Style {
    fg(Role::Untracked)
}

/// Conflicts, failures and errors.
pub fn error() -> Style {
    fg(Role::Error).add_modifier(Modifier::BOLD)
}

/// Warnings (dirty worktree on remove, …).
pub fn warning() -> Style {
    fg(Role::Warning).add_modifier(Modifier::BOLD)
}

/// Clean working tree / success marks.
pub fn clean() -> Style {
    fg(Role::Success)
}

/// Commits ahead of upstream.
pub fn ahead() -> Style {
    fg(Role::Ahead)
}

/// Commits behind upstream.
pub fn behind() -> Style {
    fg(Role::Behind)
}

/// Pin marker.
pub fn pin() -> Style {
    fg(Role::Pin)
}

/// Tag chips.
pub fn tag() -> Style {
    fg(Role::Tag)
}

/// Links / URLs.
pub fn link() -> Style {
    fg(Role::Link).add_modifier(Modifier::UNDERLINED)
}

/// Branch names.
pub fn branch() -> Style {
    fg(Role::Branch).add_modifier(Modifier::BOLD)
}

/// Abbreviated commit shas.
pub fn sha() -> Style {
    fg(Role::Sha)
}

/// Focused form label.
pub fn focus_label() -> Style {
    fg(Role::Accent).add_modifier(Modifier::BOLD)
}

/// Claude run status by state.
pub fn claude(state: RunState) -> Style {
    match state {
        RunState::Running => fg(Role::Accent).add_modifier(Modifier::BOLD),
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
        ToastLevel::Info => fg(Role::Accent),
        ToastLevel::Success => fg(Role::Success).add_modifier(Modifier::BOLD),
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
        PrState::Open => fg(Role::Success),
        PrState::Draft => dim(),
        PrState::Merged => fg(Role::Merged),
        PrState::Closed => fg(Role::Error),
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

/// `role`'s colour faded into the palette's background (`percent` of the
/// colour), for wide tinted areas; no background without the palette.
fn faded(role: Role, percent: u16) -> Style {
    let Some(colors) = current().flavor() else {
        return Style::new();
    };
    let Color::Rgb(red, green, blue) = role.rgb(colors) else {
        return Style::new();
    };
    let base = colors.base.rgb;
    let mix = |fg: u8, bg: u8| {
        let mixed = (u16::from(fg) * percent + u16::from(bg) * (100 - percent)) / 100;
        u8::try_from(mixed).unwrap_or(u8::MAX)
    };
    Style::new().bg(Color::Rgb(
        mix(red, base.r),
        mix(green, base.g),
        mix(blue, base.b),
    ))
}

/// Style of one line of a unified diff; added and removed lines are also
/// tinted green / red in truecolor themes. `muted` (a line outside the
/// selected entity) dims every line but the file and hunk headings.
pub fn diff_line(line: &str, muted: bool) -> Style {
    if line.starts_with("diff --git") {
        heading()
    } else if line.starts_with("@@") {
        fg(Role::Accent)
    } else if muted
        || line.starts_with("+++")
        || line.starts_with("---")
        || line.starts_with("index ")
    {
        dim()
    } else if line.starts_with('+') {
        fg(Role::Success).patch(faded(Role::Success, DIFF_TINT))
    } else if line.starts_with('-') {
        fg(Role::Error).patch(faded(Role::Error, DIFF_TINT))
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
        'D' => fg(Role::Error),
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
        for theme in [Theme::Dark, Theme::Light, Theme::Ansi] {
            let colours: Vec<Style> =
                with_theme(theme, || WorkState::ALL.iter().map(|s| state(*s)).collect());
            for (i, a) in colours.iter().enumerate() {
                for b in &colours[i + 1..] {
                    assert_ne!(a.fg, b.fg, "{theme:?}");
                }
            }
        }
    }

    #[test]
    fn resolve_theme() {
        let dark = || Some(true);
        assert_eq!(
            Theme::resolve(ThemeChoice::Auto, true, true, dark),
            Theme::Mono
        );
        assert_eq!(
            Theme::resolve(ThemeChoice::Dark, true, true, dark),
            Theme::Mono
        );
        assert_eq!(
            Theme::resolve(ThemeChoice::Auto, false, false, dark),
            Theme::Ansi
        );
        assert_eq!(
            Theme::resolve(ThemeChoice::Auto, false, true, dark),
            Theme::Dark
        );
        assert_eq!(
            Theme::resolve(ThemeChoice::Auto, false, true, || Some(false)),
            Theme::Light
        );
        assert_eq!(
            Theme::resolve(ThemeChoice::Auto, false, true, || None),
            Theme::Dark
        );
        assert_eq!(
            Theme::resolve(ThemeChoice::Light, false, false, dark),
            Theme::Light
        );
        assert_eq!(
            Theme::resolve(ThemeChoice::Ansi, false, true, dark),
            Theme::Ansi
        );
    }

    #[test]
    fn roles_follow_the_theme() {
        assert_eq!(dim().fg, Some(Color::DarkGray));
        let mocha = PALETTE.mocha.colors.lavender.rgb;
        let accent = with_theme(Theme::Dark, heading);
        assert_eq!(accent.fg, Some(Color::Rgb(mocha.r, mocha.g, mocha.b)));
        let mono = with_theme(Theme::Mono, || (dim(), heading()));
        assert_eq!(mono.0, Style::new().add_modifier(Modifier::DIM));
        assert_eq!(mono.1.fg, None);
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

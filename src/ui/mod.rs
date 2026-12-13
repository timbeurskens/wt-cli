//! Rendering. Pure functions of `&App` (plus scroll state in [`UiState`]).
//!
//! Layout (top → bottom):
//! - header: repo name, per-state counts as coloured chips, sort, filter
//! - body: worktree list (left, ~55%) | detail pane (right); stacked
//!   vertically when the terminal is narrower than 100 columns
//! - footer: toast / busy spinner or context-sensitive key hints
//! - overlays: help, state picker, meta form, new-worktree form, confirm

mod detail;
mod list;
mod popup;
mod review;
mod theme;

pub use review::ReviewPanes;
pub use theme::{Theme, set as set_theme};

use std::borrow::Cow;
use std::path::Path;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::symbols::merge::MergeStrategy;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, ListState, Paragraph, Wrap};
use unicode_truncate::UnicodeTruncateStr;
use unicode_width::UnicodeWidthStr;

use crate::app::{App, ClaudeStatus, Input, Mode};
use crate::claude::RunState;
use crate::meta::WorkState;
use crate::model::{GitSnapshot, Load, WorktreeKey};

/// Minimum terminal width for the side-by-side (list | detail) layout.
const WIDE_LAYOUT_MIN_WIDTH: u16 = 100;
/// Below this body height the stacked layout shows only the list.
const STACKED_DETAIL_MIN_HEIGHT: u16 = 10;
/// Widest the filter field in the header grows while editing.
const FILTER_MAX_WIDTH: u16 = 32;

/// View state that ratatui needs to persist between frames.
#[derive(Debug, Default)]
pub struct UiState {
    /// Scroll offset/selection for the worktree list.
    pub list: ListState,
    /// Pane areas and the summary pane's offset in the review view.
    pub review: ReviewPanes,
}

/// Draw the whole UI. Must not panic for any terminal size (including 0×0
/// and very small sizes) or any `App` state. When a text input has focus,
/// place the terminal cursor with `frame.set_cursor_position`.
pub fn draw(frame: &mut Frame, app: &App, ui: &mut UiState) {
    let area = frame.area();
    list::sync_selection(app, ui);
    if area.is_empty() {
        return;
    }

    let (header, body, footer) = if area.height >= 3 {
        let [h, b, f] = area.layout(&Layout::vertical([
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
        ]));
        (Some(h), b, Some(f))
    } else {
        (None, area, None)
    };

    let mut cursor = header.and_then(|h| render_header(frame, h, app));
    if let Mode::Review(view) = &app.mode {
        review::render(frame, body, app, view, &mut ui.review);
    } else {
        render_body(frame, body, app, ui);
    }
    if popup::is_open(&app.mode) {
        // Above the footer only: it keeps the popup's key hints readable.
        let behind = Rect {
            height: area.height - footer.map_or(0, |f| f.height),
            ..area
        };
        frame.buffer_mut().set_style(behind, theme::backdrop());
    }
    if let Some(f) = footer {
        render_footer(frame, f, app);
    }
    if let Some(pos) = popup::render(frame, area, app) {
        cursor = Some(pos);
    }
    if let Some(pos) = cursor.filter(|p| area.contains(*p)) {
        frame.set_cursor_position(pos);
    }
}

/// List and detail panes in one frame, side by side or stacked depending
/// on width; the panes overlap by one cell so they share the divider.
fn render_body(frame: &mut Frame, area: Rect, app: &App, ui: &mut UiState) {
    let list_focused = matches!(app.mode, Mode::Normal | Mode::Filter);
    if area.width >= WIDE_LAYOUT_MIN_WIDTH {
        let [left, right] = area.layout(
            &Layout::horizontal([Constraint::Percentage(55), Constraint::Fill(1)]).spacing(-1),
        );
        list::render(frame, left, app, ui, list_focused);
        detail::render(frame, right, app);
    } else if area.height >= STACKED_DETAIL_MIN_HEIGHT {
        // Size the list to its cards (plus borders), but never more than half.
        let rows = u16::try_from(app.view.len())
            .unwrap_or(u16::MAX)
            .saturating_mul(list::ROW_HEIGHT)
            .saturating_add(2);
        let list_h = rows.clamp(5, area.height / 2);
        let [top, bottom] = area.layout(
            &Layout::vertical([Constraint::Length(list_h), Constraint::Fill(1)]).spacing(-1),
        );
        list::render(frame, top, app, ui, list_focused);
        detail::render(frame, bottom, app);
    } else {
        list::render(frame, area, app, ui, list_focused);
    }
}

/// Rounded pane border titled `title`, merging with the borders of the
/// panes next to it into one frame.
fn pane_block(title: Line<'static>) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::border())
        .merge_borders(MergeStrategy::Fuzzy)
        .title(title)
}

/// Centred placeholder for an empty pane: a large muted glyph, `message`
/// and optionally the key that helps, as a chip.
fn render_empty_state(
    frame: &mut Frame,
    area: Rect,
    glyph: Span<'static>,
    message: &str,
    hint: Option<(&str, &str)>,
) {
    let mut lines = vec![
        Line::from(glyph).centered(),
        Line::default(),
        Line::styled(message.to_owned(), theme::dim()).centered(),
    ];
    if let Some((key, desc)) = hint {
        lines.push(Line::default());
        lines.push(Line::from(hint_spans(key, desc).to_vec()).centered());
    }
    let height = u16::try_from(lines.len()).unwrap_or(u16::MAX);
    frame.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: true }),
        area.centered_vertically(Constraint::Length(height)),
    );
}

/// `line` padded with spaces to `width` columns, so a background in its
/// style reaches across the whole row (`Paragraph` styles only the text).
fn pad_to(mut line: Line<'_>, width: usize) -> Line<'_> {
    let fill = width.saturating_sub(line.width());
    if fill > 0 {
        line.spans.push(Span::raw(" ".repeat(fill)));
    }
    line
}

/// `Title ─────────` section heading spanning `width` columns.
fn section(title: &str, width: usize) -> Line<'static> {
    let rule = width.saturating_sub(title.width() + 1);
    Line::from(vec![
        Span::styled(title.to_owned(), theme::heading()),
        Span::raw(" "),
        Span::styled("─".repeat(rule), theme::border()),
    ])
}

/// ` wt  repo  ● 3  ◎ 1 …        ⠋ ✻ 1  sort smart` on a tinted bar; the
/// filter replaces the state counts while it is shown.
fn render_header(frame: &mut Frame, area: Rect, app: &App) -> Option<Position> {
    frame.render_widget(Block::new().style(theme::bar()), area);
    let filtering = matches!(app.mode, Mode::Filter);
    let filter_value = app.filter.value();
    let show_filter = filtering || !filter_value.is_empty();

    let title = header_title(app);
    let status = header_status(app);
    let [title_area, middle, status_area] = area.layout(&Layout::horizontal([
        Constraint::Length(title.width() as u16),
        Constraint::Fill(1),
        Constraint::Length(status.width() as u16),
    ]));
    frame.render_widget(Paragraph::new(title), title_area);
    frame.render_widget(Paragraph::new(status).right_aligned(), status_area);

    if !show_filter {
        frame.render_widget(Paragraph::new(header_counts(app)), middle);
        return None;
    }
    let width = (filter_value.width() as u16)
        .saturating_add(4)
        .max(if filtering { 18 } else { 0 })
        .min(FILTER_MAX_WIDTH)
        .min(middle.width);
    let [filter_area, _] = middle.layout(&Layout::horizontal([
        Constraint::Length(width),
        Constraint::Fill(1),
    ]));
    if filter_area.width < 4 {
        return None;
    }
    let [slash, input_area] = filter_area.layout(&Layout::horizontal([
        Constraint::Length(2),
        Constraint::Fill(1),
    ]));
    let slash_style = if filtering {
        theme::key()
    } else {
        theme::dim()
    };
    frame.render_widget(Paragraph::new(Span::styled(" /", slash_style)), slash);
    let style = if filtering {
        theme::bold()
    } else {
        theme::matched()
    };
    render_input(frame, input_area, &app.filter, style, filtering)
}

/// Left part of the header: logo pill and repo name.
fn header_title(app: &App) -> Line<'static> {
    Line::from(vec![
        Span::styled(" wt ", theme::title_pill()),
        Span::raw(" "),
        Span::styled(app.repo_name.clone(), theme::bold()),
    ])
}

/// Per-state counts as coloured `glyph count` pairs.
fn header_counts(app: &App) -> Line<'static> {
    let mut spans = Vec::new();
    for (state, count) in WorkState::ALL.iter().zip(app.state_counts()) {
        if count == 0 {
            continue;
        }
        spans.push(Span::raw("  "));
        spans.push(Span::styled(
            format!("{} {count}", state.icon()),
            theme::state(*state),
        ));
    }
    Line::from(spans)
}

/// Right part of the header: loading spinner, active Claude runs,
/// hide-done indicator, sort.
fn header_status(app: &App) -> Line<'static> {
    let mut spans = Vec::new();
    if app.loading {
        spans.push(Span::styled(theme::spinner(app.tick), theme::key()));
        spans.push(Span::raw("  "));
    }
    let active = app.claude_active();
    if active > 0 {
        spans.push(Span::styled(
            format!(
                "{} {} {active}",
                theme::spinner(app.tick),
                theme::CLAUDE_GLYPH
            ),
            theme::claude(RunState::Running),
        ));
        spans.push(Span::raw("  "));
    }
    if app.hide_done {
        spans.push(Span::styled(
            format!("{} hidden", WorkState::Done.icon()),
            theme::dim(),
        ));
        spans.push(Span::raw("  "));
    }
    spans.extend([
        Span::styled("sort ", theme::dim()),
        Span::styled(app.sort.label(), theme::label()),
        Span::raw(" "),
    ]);
    Line::from(spans)
}

/// Busy spinner, toast, or key hints for the current mode.
fn render_footer(frame: &mut Frame, area: Rect, app: &App) {
    let line = if let Some(label) = &app.busy {
        Line::from(vec![
            Span::raw(" "),
            Span::styled(theme::spinner(app.tick), theme::key()),
            Span::raw(" "),
            Span::styled(label.clone(), theme::bold()),
        ])
    } else if let Some(toast) = app.toast.as_ref().filter(|t| app.tick < t.until_tick) {
        let pad = if theme::tinted() { " " } else { "" };
        Line::from(vec![
            Span::raw(" "),
            Span::styled(
                format!(
                    "{pad}{} {}{pad}",
                    theme::toast_icon(toast.level),
                    toast.text
                ),
                theme::toast_pill(toast.level),
            ),
        ])
    } else {
        let mut hints = mode_hints(&app.mode, app.has_remote).to_vec();
        if let Mode::Review(view) = &app.mode
            && app.claude_of(&view.key).is_none()
        {
            // Nothing to dismiss, and `c` starts a fresh prompt.
            hints.retain(|(key, _)| *key != "x");
            for hint in &mut hints {
                if hint.0 == "c" {
                    hint.1 = "prompt";
                }
            }
        }
        hint_line(&fitting_hints(&hints, usize::from(area.width)))
    };
    frame.render_widget(Paragraph::new(line).style(theme::bar()), area);
}

/// Actions of the review view; the accept key publishes a PR when there is
/// a remote, else merges.
macro_rules! review_hints {
    ($accept:literal) => {
        &[
            ("a", $accept),
            ("m", "merge into…"),
            ("c", "follow up"),
            ("x", "dismiss"),
            ("d", "discard"),
            ("n/p", "next/prev"),
            ("j/k", "select"),
            ("{/}", "entity"),
            ("space/pgup", "scroll"),
            ("o", "editor"),
            ("C", "claude"),
            ("r", "reload"),
            // Last: `fitting_hints` always keeps it.
            ("esc", "back"),
        ]
    };
}

/// Short key hints for each mode, as `(key, description)` pairs.
fn mode_hints(mode: &Mode, has_remote: bool) -> &'static [(&'static str, &'static str)] {
    match mode {
        Mode::Normal => &[
            ("n", "new"),
            ("e", "edit"),
            ("s", "state"),
            ("N", "notes"),
            ("p", "pin"),
            ("d", "remove"),
            ("c", "claude"),
            ("R", "review"),
            ("m", "merge"),
            ("↵", "cd"),
            ("/", "filter"),
            ("q", "quit"),
            // Last: `fitting_hints` always keeps it.
            ("?", "help"),
        ],
        Mode::Filter => &[
            ("type", "to filter"),
            ("↑↓", "move"),
            ("↵", "keep"),
            ("esc", "clear"),
        ],
        Mode::Help { .. } => &[("j/k", "scroll"), ("any key", "close")],
        Mode::StatePicker { .. } => &[
            ("j/k", "move"),
            ("1-6", "pick"),
            ("↵", "apply"),
            ("esc", "cancel"),
        ],
        Mode::EditMeta(_) => &[
            ("tab", "next"),
            ("⇧tab", "prev"),
            ("←/→", "state"),
            ("↵", "save"),
            ("esc", "cancel"),
        ],
        Mode::NewWorktree(_) => &[
            ("tab", "next/accept"),
            ("^n/^p", "suggestions"),
            ("↵", "create"),
            ("esc", "cancel"),
        ],
        Mode::ClaudePrompt(form) if form.session.is_some() => {
            &[("↵", "run"), ("tab", "session"), ("esc", "cancel")]
        }
        Mode::ClaudePrompt(_) => &[("↵", "run"), ("esc", "cancel")],
        Mode::Review(_) if has_remote => review_hints!("publish PR"),
        Mode::Review(_) => review_hints!("merge"),
        Mode::SwitchBranch(_) => &[
            ("^n/^p", "pick"),
            ("tab", "accept"),
            ("↵", "switch"),
            ("esc", "cancel"),
        ],
        Mode::MergeInto(_) => &[
            ("j/k", "target"),
            ("s", "style"),
            ("↵", "merge"),
            ("esc", "cancel"),
        ],
        Mode::Confirm { .. } => &[
            ("y", "confirm"),
            ("n", "cancel"),
            ("f", "force"),
            ("b", "branch"),
        ],
    }
}

/// Display width of one hint as rendered by [`hint_line`], with its separator.
fn hint_width((key, desc): &(&str, &str)) -> usize {
    2 + spans_width(&hint_spans(key, desc))
}

/// `key desc` with the key as a chip (padded only where chips are tinted).
fn hint_spans(key: &str, desc: &str) -> [Span<'static>; 2] {
    let key = if theme::tinted() {
        format!(" {key} ")
    } else {
        key.to_owned()
    };
    [
        Span::styled(key, theme::key_chip()),
        Span::styled(format!(" {desc}"), theme::dim()),
    ]
}

/// The hints that fit completely in `width` columns. A hint is never cut in
/// half; when some must go, the last one (the help hint) is kept and the
/// ones before it are dropped from the end.
fn fitting_hints<'a>(hints: &'a [(&'a str, &'a str)], width: usize) -> Vec<(&'a str, &'a str)> {
    let total: usize = hints.iter().map(hint_width).sum();
    let Some((last, rest)) = hints.split_last() else {
        return Vec::new();
    };
    if total <= width {
        return hints.to_vec();
    }
    let mut budget = width.saturating_sub(hint_width(last));
    let mut out: Vec<(&str, &str)> = rest
        .iter()
        .take_while(|h| {
            let w = hint_width(h);
            let fits = w <= budget;
            budget = budget.saturating_sub(w);
            fits
        })
        .copied()
        .collect();
    out.push(*last);
    out
}

/// Render `key desc  key desc …` as a styled line.
fn hint_line(hints: &[(&str, &str)]) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    for (i, (key, desc)) in hints.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("  "));
        }
        spans.extend(hint_spans(key, desc));
    }
    Line::from(spans)
}

/// Render a single-line text input with horizontal scrolling (tui-input's
/// `visual_scroll`). Returns the cursor position when `focused`.
fn render_input(
    frame: &mut Frame,
    area: Rect,
    input: &Input,
    style: ratatui::style::Style,
    focused: bool,
) -> Option<Position> {
    if area.is_empty() {
        return None;
    }
    // Keep one column free so the cursor fits after the last character.
    let text_width = usize::from(area.width.saturating_sub(1)).max(1);
    let scroll = input.visual_scroll(text_width);
    let scroll_u16 = u16::try_from(scroll).unwrap_or(u16::MAX);
    frame.render_widget(
        Paragraph::new(Span::styled(input.value().to_owned(), style)).scroll((0, scroll_u16)),
        area,
    );
    if !focused {
        return None;
    }
    let offset = input.visual_cursor().saturating_sub(scroll);
    let offset = u16::try_from(offset)
        .unwrap_or(u16::MAX)
        .min(area.width.saturating_sub(1));
    Some(Position::new(area.x.saturating_add(offset), area.y))
}

/// Truncate `s` to at most `width` display columns, ending with `…` when cut.
fn truncate(s: &str, width: usize) -> Cow<'_, str> {
    if s.width() <= width {
        return Cow::Borrowed(s);
    }
    if width == 0 {
        return Cow::Borrowed("");
    }
    let (head, _) = s.unicode_truncate(width - 1);
    Cow::Owned(format!("{head}…"))
}

/// Truncate `s` from the start (`…tail`) to at most `width` columns; used
/// for paths where the end is the most informative part.
fn truncate_start(s: &str, width: usize) -> Cow<'_, str> {
    if s.width() <= width {
        return Cow::Borrowed(s);
    }
    if width == 0 {
        return Cow::Borrowed("");
    }
    let (tail, _) = s.unicode_truncate_start(width - 1);
    Cow::Owned(format!("…{tail}"))
}

/// Display a path, abbreviating the home directory to `~`.
pub(crate) fn display_path(path: &Path, home: Option<&Path>) -> String {
    if let Some(rest) = home.and_then(|h| path.strip_prefix(h).ok()) {
        if rest.as_os_str().is_empty() {
            return "~".to_owned();
        }
        return format!("~/{}", rest.display());
    }
    path.display().to_string()
}

/// Compact git badges: `+3 ~2 ?1 !1 ↑1 ↓2`, `✓` when clean, `⋯` while
/// loading, `✗` when the snapshot failed.
fn git_badges(snapshot: &Load<GitSnapshot>) -> Vec<Span<'static>> {
    let snap = match snapshot {
        Load::Pending => return vec![Span::styled("⋯", theme::dim())],
        Load::Failed(_) => return vec![Span::styled("✗", theme::error())],
        Load::Ready(s) => s,
    };
    let st = &snap.status;
    let mut spans = Vec::new();
    let mut push = |text: String, style| {
        if !spans.is_empty() {
            spans.push(Span::raw(" "));
        }
        spans.push(Span::styled(text, style));
    };
    for (n, sigil, style) in [
        (st.staged, '+', theme::staged()),
        (st.modified, '~', theme::modified()),
        (st.untracked, '?', theme::untracked()),
        (st.conflicted, '!', theme::error()),
    ] {
        if n > 0 {
            push(format!("{sigil}{n}"), style);
        }
    }
    if st.is_clean() {
        push("✓".to_owned(), theme::clean());
    }
    if let Some(n) = st.ahead.filter(|n| *n > 0) {
        push(format!("↑{n}"), theme::ahead());
    }
    if let Some(n) = st.behind.filter(|n| *n > 0) {
        push(format!("↓{n}"), theme::behind());
    }
    spans
}

/// Claude status badge of a worktree: a spinner while starting or running,
/// else [`theme::CLAUDE_GLYPH`] coloured by outcome; `None` without a run.
fn claude_badge(app: &App, key: &WorktreeKey) -> Option<Span<'static>> {
    let state = match app.claude_status(key)? {
        ClaudeStatus::Starting => RunState::Running,
        ClaudeStatus::Run(run) => run.state,
    };
    Some(Span::styled(
        theme::claude_glyph(state, app.tick),
        theme::claude(state),
    ))
}

/// `#12✓` badge of a worktree's pull request, coloured by PR state and CI
/// checks; `None` without a known PR.
fn pr_badge(app: &App, wt: &crate::model::Worktree) -> Option<Vec<Span<'static>>> {
    let pr = app.pr_of(wt)?;
    let mut spans = vec![Span::styled(format!("#{}", pr.number), theme::pr(pr.state))];
    let glyph = theme::checks_glyph(pr.checks);
    if !glyph.is_empty() && pr.state.is_open() {
        spans.push(Span::styled(glyph, theme::checks(pr.checks)));
    }
    Some(spans)
}

/// Total display width of `spans`.
fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(Span::width).sum()
}

#[cfg(test)]
pub(crate) mod test_support {
    //! Synthetic `App` fixtures and rendering helpers shared by UI tests.

    use std::path::PathBuf;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;

    use super::{UiState, draw};
    use crate::app::{
        App, AppInit, ClaudeField, ClaudeForm, ConfirmKind, Input, MergeForm, MergeTarget,
        MetaField, MetaForm, Mode, NewField, NewForm, ReviewView, SortKey, SwitchForm,
    };
    use crate::claude::{ClaudeRun, Resume, RunState};
    use crate::config::{Config, PathContext};
    use crate::git::{CommitInfo, FileChange, StatusSummary, WorktreeInfo};
    use crate::merge::CleanTarget;
    use crate::meta::{MetaFile, WorkState, WorktreeMeta};
    use crate::model::{GitSnapshot, Load, Worktree, WorktreeKey};
    use crate::review::{PublishRequest, ReviewDiff};
    use crate::semantic::{ChangeKind, ChangedFile, EntityDiff, SemanticSummary};

    pub const NOW: i64 = 1_750_000_000;

    fn info(key: WorktreeKey, path: &str, branch: Option<&str>) -> WorktreeInfo {
        WorktreeInfo {
            is_main: key == WorktreeKey::Main,
            key,
            path: PathBuf::from(path),
            head: Some("0123456789abcdef0123456789abcdef01234567".to_owned()),
            branch: branch.map(str::to_owned),
            is_bare: false,
            is_detached: branch.is_none(),
            locked: None,
            prunable: None,
        }
    }

    fn snapshot() -> GitSnapshot {
        GitSnapshot {
            status: StatusSummary {
                staged: 1,
                modified: 2,
                untracked: 1,
                conflicted: 0,
                upstream: Some("origin/feat/login".to_owned()),
                ahead: Some(3),
                behind: Some(1),
                files: vec![
                    FileChange {
                        path: "src/a.rs".into(),
                        orig_path: None,
                        index: 'M',
                        worktree: '.',
                    },
                    FileChange {
                        path: "src/b.rs".into(),
                        orig_path: None,
                        index: '.',
                        worktree: 'M',
                    },
                    FileChange {
                        path: "src/new.rs".into(),
                        orig_path: Some("src/old.rs".into()),
                        index: 'R',
                        worktree: 'M',
                    },
                    FileChange {
                        path: "notes.txt".into(),
                        orig_path: None,
                        index: '?',
                        worktree: '?',
                    },
                ],
            },
            commits: vec![
                CommitInfo {
                    sha: "abc1234".into(),
                    subject: "Add login form".into(),
                    author: "t".into(),
                    timestamp: NOW - 3 * 3600,
                },
                CommitInfo {
                    sha: "def5678".into(),
                    subject: "Scaffold auth module".into(),
                    author: "t".into(),
                    timestamp: NOW - 2 * 86_400,
                },
            ],
            ahead_of_base: Some(2),
        }
    }

    /// An app with five worktrees covering ready/pending/failed snapshots,
    /// detached, locked, prunable and bare entries.
    pub fn app() -> App {
        let main = Worktree {
            info: info(WorktreeKey::Main, "/home/u/repo", Some("main")),
            snapshot: Load::Ready(GitSnapshot::default()),
        };
        let login = Worktree {
            info: info(
                WorktreeKey::Linked("login".into()),
                "/home/u/repo.worktrees/feat-login",
                Some("feat/login"),
            ),
            snapshot: Load::Ready(snapshot()),
        };
        let mut locked_info = info(
            WorktreeKey::Linked("spike".into()),
            "/home/u/repo.worktrees/spike",
            None,
        );
        locked_info.locked = Some("on usb drive".into());
        let spike = Worktree {
            info: locked_info,
            snapshot: Load::Pending,
        };
        let mut gone_info = info(
            WorktreeKey::Linked("gone".into()),
            "/tmp/gone",
            Some("old/thing"),
        );
        gone_info.prunable = Some("gitdir file points to non-existent location".into());
        let gone = Worktree {
            info: gone_info,
            snapshot: Load::Failed("no such directory".into()),
        };
        let done = Worktree {
            info: info(
                WorktreeKey::Linked("docs".into()),
                "/home/u/repo.worktrees/docs",
                Some("docs/readme"),
            ),
            snapshot: Load::Ready(GitSnapshot::default()),
        };

        let mut meta = MetaFile {
            main: Some(WorktreeMeta {
                purpose: "Integration branch".into(),
                ..WorktreeMeta::default()
            }),
            ..MetaFile::default()
        };
        meta.worktrees.insert(
            "login".into(),
            WorktreeMeta {
                purpose: "Implement the OAuth login flow with refresh tokens and remember-me"
                    .into(),
                state: WorkState::Review,
                tags: vec!["auth".into(), "frontend".into()],
                notes: "Waiting on API review.\nSecond line of notes.".into(),
                link: Some("https://example.com/pr/42".into()),
                pinned: true,
                created_at: Some(NOW - 30 * 86_400),
                updated_at: Some(NOW - 86_400),
                merged: None,
            },
        );
        meta.worktrees.insert(
            "spike".into(),
            WorktreeMeta {
                purpose: "Try a new parser".into(),
                state: WorkState::Blocked,
                ..WorktreeMeta::default()
            },
        );
        meta.worktrees.insert(
            "docs".into(),
            WorktreeMeta {
                state: WorkState::Done,
                ..WorktreeMeta::default()
            },
        );

        // `App` has private fields, so build it through `App::new` and then
        // overwrite the public state the UI reads.
        let mut app = App::new(AppInit {
            repo_name: "repo".into(),
            path_ctx: PathContext {
                repo_name: "repo".into(),
                repo_root: PathBuf::from("/home/u/repo"),
                home: Some(PathBuf::from("/home/u")),
            },
            config: Config::default(),
            default_base: Some("main".into()),
            meta,
            now: NOW,
            has_remote: false,
        });
        app.worktrees = vec![main, login, spike, gone, done];
        app.branches = vec![
            "main".into(),
            "feat/login".into(),
            "feat/logout".into(),
            "old/thing".into(),
        ];
        app.view = vec![1, 0, 2, 3, 4];
        app.selected = 0;
        app.filter = Input::default();
        app.sort = SortKey::Smart;
        app.hide_done = false;
        app.mode = Mode::Normal;
        app.toast = None;
        app.loading = false;
        app.busy = None;
        app.now = NOW;
        app.tick = 3;
        app
    }

    /// A Claude run in `state` with every optional field filled.
    pub fn claude_run(state: RunState) -> ClaudeRun {
        let finished = state != RunState::Running;
        ClaudeRun {
            prompt: "Make the login flow handle expired refresh tokens gracefully".into(),
            started_at: NOW - 200,
            pid: Some(4242),
            resumed: None,
            state,
            exit_code: finished.then_some(i32::from(state == RunState::Failed)),
            finished_at: finished.then_some(NOW - 8),
            session_id: Some("sess-1".into()),
            activity: Some("Bash cargo test --workspace".into()),
            result: finished.then(|| {
                (1..=12)
                    .map(|i| format!("Result line {i}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            }),
            turns: Some(12),
            cost_micros: Some(431_000),
            duration_ms: Some(192_000),
            permission_denials: 2,
        }
    }

    /// `app()` plus Claude runs: feat/login done, spike running, main failed.
    pub fn app_with_claude() -> App {
        let mut app = app();
        app.claude.insert(
            WorktreeKey::Linked("login".into()),
            claude_run(RunState::Succeeded),
        );
        app.claude.insert(
            WorktreeKey::Linked("spike".into()),
            claude_run(RunState::Running),
        );
        app.claude
            .insert(WorktreeKey::Main, claude_run(RunState::Failed));
        app
    }

    /// One app per mode (plus a few interesting variants).
    pub fn all_modes() -> Vec<Mode> {
        let meta_form = MetaForm {
            key: WorktreeKey::Linked("login".into()),
            title: "feat/login".into(),
            purpose: Input::from("Implement the OAuth login flow"),
            state: WorkState::Review,
            tags: Input::from("auth, frontend"),
            link: Input::from("https://example.com/pr/42"),
            focus: MetaField::Purpose,
        };
        let new_form = NewForm {
            branch: Input::from("feat/lo"),
            base: Input::from("main"),
            purpose: Input::default(),
            focus: NewField::Branch,
            suggestions: vec!["feat/logout".into()],
            suggestion: Some(0),
            error: Some("branch already checked out".into()),
        };
        vec![
            Mode::Normal,
            Mode::Filter,
            Mode::Help { scroll: 0 },
            Mode::Help { scroll: 500 },
            Mode::StatePicker { selected: 2 },
            Mode::StatePicker { selected: 99 },
            Mode::EditMeta(meta_form.clone()),
            Mode::EditMeta(MetaForm {
                focus: MetaField::State,
                ..meta_form.clone()
            }),
            Mode::EditMeta(MetaForm {
                focus: MetaField::Link,
                ..meta_form
            }),
            Mode::NewWorktree(new_form.clone()),
            Mode::NewWorktree(NewForm {
                focus: NewField::Purpose,
                ..new_form
            }),
            Mode::NewWorktree(NewForm::default()),
            Mode::Confirm {
                kind: ConfirmKind::Remove {
                    key: WorktreeKey::Linked("login".into()),
                    name: "feat/login".into(),
                    path: PathBuf::from("/home/u/repo.worktrees/feat-login"),
                    branch: Some("feat/login".into()),
                    dirty: true,
                    force: true,
                    delete_branch: false,
                },
                hint: Some("uncommitted changes — press f to force".into()),
            },
            Mode::Confirm {
                kind: ConfirmKind::Prune { orphans: 2 },
                hint: None,
            },
            Mode::ClaudePrompt(ClaudeForm::new(
                WorktreeKey::Linked("login".into()),
                "feat/login".into(),
                PathBuf::from("/home/u/repo.worktrees/feat-login"),
                None,
            )),
            Mode::ClaudePrompt(ClaudeForm {
                prompt: Input::from("x".repeat(200)),
                session: Some(Resume::Id("sess-1".into())),
                continue_session: true,
                focus: ClaudeField::Session,
                error: Some("type a prompt for Claude".into()),
                ..ClaudeForm::new(
                    WorktreeKey::Linked("login".into()),
                    "feat/login".into(),
                    PathBuf::from("/home/u/repo.worktrees/feat-login"),
                    None,
                )
            }),
            Mode::Confirm {
                kind: ConfirmKind::StopClaude {
                    key: WorktreeKey::Linked("spike".into()),
                    name: "spike".into(),
                },
                hint: None,
            },
            Mode::Review(review_view(Load::Ready(review_diff()))),
            Mode::Review(ReviewView {
                scroll: 10_000,
                ..review_view(Load::Ready(review_diff()))
            }),
            Mode::Review(review_selected(3)),
            Mode::Review(review_view(Load::Pending)),
            Mode::Review(review_view(Load::Failed("bad revision".into()))),
            Mode::Review(review_view(Load::Ready(ReviewDiff {
                base: "main".into(),
                ..ReviewDiff::default()
            }))),
            Mode::MergeInto(merge_form()),
            Mode::MergeInto(MergeForm {
                changes: 0,
                error: Some("main has uncommitted changes".into()),
                ..merge_form()
            }),
            Mode::Confirm {
                kind: ConfirmKind::Publish {
                    key: WorktreeKey::Linked("login".into()),
                    name: "feat/login".into(),
                    req: PublishRequest {
                        path: PathBuf::from("/home/u/repo.worktrees/feat-login"),
                        branch: "feat/login".into(),
                        base: Some("main".into()),
                        title: "Implement the OAuth login flow".into(),
                        body: "body".into(),
                    },
                    changes: 3,
                    existing: None,
                },
                hint: None,
            },
            Mode::SwitchBranch(switch_form("")),
            Mode::SwitchBranch(SwitchForm {
                suggestions: vec!["feat/logout".into(), "old/thing".into()],
                suggestion: Some(1),
                error: Some("type or pick a branch".into()),
                ..switch_form("feat/lo")
            }),
            Mode::SwitchBranch(SwitchForm {
                current: None,
                ..switch_form("main")
            }),
            Mode::Confirm {
                kind: ConfirmKind::Rebase {
                    key: WorktreeKey::Linked("login".into()),
                    name: "feat/login".into(),
                    path: PathBuf::from("/home/u/repo.worktrees/feat-login"),
                    onto: "origin/main".into(),
                },
                hint: None,
            },
            Mode::Confirm {
                kind: ConfirmKind::CleanMerged {
                    targets: vec![CleanTarget {
                        key: WorktreeKey::Linked("docs".into()),
                        path: PathBuf::from("/home/u/repo.worktrees/docs"),
                        branch: "docs/readme".into(),
                        head: "0123".into(),
                        reason: "PR #9 merged".into(),
                    }],
                    skipped: vec![(
                        "feat/login".into(),
                        "has uncommitted or untracked files".into(),
                    )],
                },
                hint: None,
            },
        ]
    }

    /// Switch form for the `feat/login` worktree with `typed` in its input.
    pub fn switch_form(typed: &str) -> SwitchForm {
        SwitchForm {
            branch: Input::from(typed),
            ..SwitchForm::new(
                WorktreeKey::Linked("login".into()),
                "feat/login".into(),
                PathBuf::from("/home/u/repo.worktrees/feat-login"),
                Some("feat/login".into()),
            )
        }
    }

    pub fn review_diff() -> ReviewDiff {
        let mut diff = crate::review::parse_patch(
            "diff --git a/src/auth.rs b/src/auth.rs\n\
             index 1..2 100644\n\
             --- a/src/auth.rs\n\
             +++ b/src/auth.rs\n\
             @@ -1,2 +1,2 @@\n\
             -fn refresh() {}\n\
             +fn refresh() -> Result<Token> {}\n\
             \tunchanged\n",
        );
        diff.base = "main".into();
        diff.commits = vec![CommitInfo {
            sha: "abc1234".into(),
            subject: "Handle expired refresh tokens".into(),
            author: "claude".into(),
            timestamp: NOW - 60,
        }];
        diff.untracked = vec!["src/token_cache.rs".into()];
        let entity = |file: &str, kind: &str, name: &str, change, cosmetic, lines| EntityDiff {
            file: file.into(),
            kind: kind.into(),
            name: name.into(),
            change,
            from: None,
            old_file: None,
            cosmetic,
            lines: Some(lines),
            old_lines: None,
        };
        diff.semantic = SemanticSummary {
            entities: vec![
                entity(
                    "src/auth.rs",
                    "function",
                    "refresh",
                    ChangeKind::Modified,
                    false,
                    (1, 1),
                ),
                entity(
                    "src/auth.rs",
                    "function",
                    "normalize",
                    ChangeKind::Modified,
                    true,
                    (5, 7),
                ),
                entity(
                    "src/token_cache.rs",
                    "struct",
                    "TokenCache",
                    ChangeKind::Added,
                    false,
                    (1, 4),
                ),
            ],
            files: vec![
                ChangedFile {
                    path: "Cargo.lock".into(),
                    regions: 4,
                    ..ChangedFile::default()
                },
                ChangedFile {
                    path: "logo.png".into(),
                    not_analysed: Some("binary".into()),
                    ..ChangedFile::default()
                },
                ChangedFile {
                    path: "src/auth.rs".into(),
                    ..ChangedFile::default()
                },
                ChangedFile {
                    path: "src/token_cache.rs".into(),
                    untracked: true,
                    ..ChangedFile::default()
                },
            ],
            unavailable: None,
        };
        diff
    }

    fn review_view(diff: Load<ReviewDiff>) -> ReviewView {
        ReviewView {
            key: WorktreeKey::Linked("login".into()),
            name: "feat/login".into(),
            path: PathBuf::from("/home/u/repo.worktrees/feat-login"),
            diff,
            scroll: 0,
            selected: None,
            excerpt: None,
            reselect: None,
        }
    }

    /// The review fixture with change-summary row `row` selected.
    pub fn review_selected(row: usize) -> ReviewView {
        let diff = review_diff();
        let excerpt = crate::review::excerpt(&diff, diff.semantic.rows()[row]);
        ReviewView {
            selected: Some(row),
            excerpt: Some(excerpt),
            ..review_view(Load::Ready(diff))
        }
    }

    pub fn merge_form() -> MergeForm {
        MergeForm {
            key: WorktreeKey::Linked("login".into()),
            source_path: PathBuf::from("/home/u/repo.worktrees/feat-login"),
            source_branch: "feat/login".into(),
            targets: vec![
                MergeTarget {
                    key: WorktreeKey::Main,
                    branch: "main".into(),
                    path: PathBuf::from("/home/u/repo"),
                    dirty: false,
                },
                MergeTarget {
                    key: WorktreeKey::Linked("docs".into()),
                    branch: "docs/readme".into(),
                    path: PathBuf::from("/home/u/repo.worktrees/docs"),
                    dirty: true,
                },
            ],
            selected: 0,
            style: crate::merge::MergeStyle::Merge,
            changes: 4,
            subject: "Implement the OAuth login flow".into(),
            error: None,
        }
    }

    pub const SIZES: &[(u16, u16)] = &[
        (0, 0),
        (1, 1),
        (2, 1),
        (1, 5),
        (10, 3),
        (40, 12),
        (80, 24),
        (99, 30),
        (100, 30),
        (120, 40),
        (200, 60),
    ];

    /// Render `app` at `width`×`height` and return the buffer.
    pub fn render(app: &App, width: u16, height: u16) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test backend");
        let mut ui = UiState::default();
        terminal.draw(|f| draw(f, app, &mut ui)).expect("draw");
        terminal.backend().buffer().clone()
    }

    /// Buffer contents as text, one line per row (wide-char continuation
    /// cells contribute nothing).
    pub fn text(buf: &Buffer) -> String {
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    /// Render at `width`×`height` and return the text.
    pub fn screen(app: &App, width: u16, height: u16) -> String {
        text(&render(app, width, height))
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{self, NOW, SIZES, screen};
    use super::*;
    use crate::app::{Toast, ToastLevel};

    #[test]
    fn never_panics_in_any_mode_or_size() {
        for mode in test_support::all_modes() {
            for loading in [false, true] {
                for claude in [false, true] {
                    let mut app = if claude {
                        test_support::app_with_claude()
                    } else {
                        test_support::app()
                    };
                    app.mode = mode.clone();
                    app.loading = loading;
                    // Every row selected once, so the detail pane shows each run.
                    for selected in 0..app.view.len() {
                        app.selected = selected;
                        for &(w, h) in SIZES {
                            let _ = test_support::render(&app, w, h);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn header_counts_active_claude_runs() {
        let app = test_support::app_with_claude();
        let s = screen(&app, 140, 30);
        let header = s.lines().next().unwrap_or_default();
        assert!(
            header.contains(&format!("{} ✻ 1", theme::spinner(app.tick))),
            "{header}"
        );
        let s = screen(&test_support::app(), 140, 30);
        assert!(!s.lines().next().unwrap_or_default().contains('✻'));
    }

    #[test]
    fn claude_badges_by_state() {
        let app = test_support::app_with_claude();
        let badge =
            |key: &WorktreeKey| claude_badge(&app, key).map(|s| (s.content.to_string(), s.style));
        assert_eq!(
            badge(&WorktreeKey::Linked("login".into())),
            Some(("✻".into(), theme::claude(RunState::Succeeded)))
        );
        assert_eq!(
            badge(&WorktreeKey::Linked("spike".into())),
            Some((
                theme::spinner(app.tick).into(),
                theme::claude(RunState::Running)
            ))
        );
        assert_eq!(
            badge(&WorktreeKey::Main).map(|b| b.1),
            Some(theme::claude(RunState::Failed))
        );
        assert_eq!(badge(&WorktreeKey::Linked("docs".into())), None);
    }

    #[test]
    fn never_panics_with_empty_app() {
        let mut app = test_support::app();
        app.worktrees.clear();
        app.view.clear();
        app.selected = 7;
        for mode in test_support::all_modes() {
            app.mode = mode;
            for &(w, h) in SIZES {
                let _ = test_support::render(&app, w, h);
            }
        }
    }

    #[test]
    fn never_panics_with_out_of_range_view() {
        let mut app = test_support::app();
        app.view = vec![0, 42];
        app.selected = 1;
        for &(w, h) in SIZES {
            let _ = test_support::render(&app, w, h);
        }
    }

    #[test]
    fn header_shows_repo_counts_and_sort() {
        let app = test_support::app();
        let s = screen(&app, 120, 30);
        let header = s.lines().next().unwrap_or_default();
        assert!(header.contains(" wt  repo"), "{header}");
        assert!(header.contains("● 2"), "active chip: {header}");
        assert!(header.contains("◎ 1"), "review chip: {header}");
        assert!(header.contains("✖ 1"), "blocked chip: {header}");
        assert!(header.contains("✔ 1"), "done chip: {header}");
        assert!(
            !header.contains("○"),
            "zero planned count skipped: {header}"
        );
        assert!(header.contains("sort smart"), "{header}");
    }

    #[test]
    fn header_shows_hidden_and_spinner() {
        let mut app = test_support::app();
        app.hide_done = true;
        app.loading = true;
        let s = screen(&app, 120, 30);
        let header = s.lines().next().unwrap_or_default();
        assert!(header.contains("hidden"), "{header}");
        assert!(header.contains(theme::spinner(app.tick)), "{header}");
    }

    #[test]
    fn filter_mode_shows_filter_and_sets_cursor() {
        let mut app = test_support::app();
        app.filter = Input::from("log");
        app.mode = Mode::Filter;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).expect("backend");
        let mut ui = UiState::default();
        terminal.draw(|f| draw(f, &app, &mut ui)).expect("draw");
        let s = test_support::text(terminal.backend().buffer());
        let header = s.lines().next().unwrap_or_default();
        assert!(header.contains(" /log"), "{header}");
        let pos = terminal.get_cursor_position().expect("cursor");
        assert_eq!(pos.y, 0);
        let col = header
            .find("/log")
            .map_or_default(|b| header[..b].chars().count());
        assert_eq!(usize::from(pos.x), col + 1 + 3, "cursor after 'log'");
    }

    #[test]
    fn narrow_footer_drops_whole_hints_but_keeps_help() {
        let app = test_support::app();
        for width in [20, 40, 60, 80] {
            let s = screen(&app, width, 24);
            let footer = s.lines().last().unwrap_or_default().trim_end().to_owned();
            assert!(footer.ends_with("? help"), "{width}: {footer}");
            assert!(
                footer.starts_with(" n new") || width < 30,
                "{width}: {footer}"
            );
        }
        let hints = [("a", "aa"), ("b", "bb"), ("?", "help")];
        assert_eq!(fitting_hints(&hints, 100).len(), 3);
        assert_eq!(fitting_hints(&hints, 14), [("a", "aa"), ("?", "help")]);
        assert_eq!(fitting_hints(&hints, 3), [("?", "help")]);
        assert_eq!(fitting_hints(&[], 10), Vec::<(&str, &str)>::new());
    }

    #[test]
    fn footer_hints_toast_and_busy() {
        let mut app = test_support::app();
        let s = screen(&app, 120, 30);
        let footer = s.lines().last().unwrap_or_default().to_owned();
        assert!(footer.contains("n new"), "{footer}");
        assert!(footer.contains("? help"), "{footer}");

        app.toast = Some(Toast {
            text: "Saved".into(),
            level: ToastLevel::Success,
            until_tick: 10,
        });
        let s = screen(&app, 120, 30);
        assert!(s.lines().last().unwrap_or_default().contains("✓ Saved"));

        app.tick = 10;
        let s = screen(&app, 120, 30);
        assert!(!s.contains("Saved"), "expired toast hidden");

        app.busy = Some("Creating feat/x…".into());
        let s = screen(&app, 120, 30);
        assert!(
            s.lines()
                .last()
                .unwrap_or_default()
                .contains("Creating feat/x…")
        );
    }

    #[test]
    fn wide_layout_is_side_by_side_and_narrow_is_stacked() {
        let app = test_support::app();
        let wide = screen(&app, 120, 30);
        // The list and detail titles share a row in the wide layout.
        let row = wide.lines().nth(1).unwrap_or_default();
        assert!(
            row.contains("Worktrees") && row.contains("Details"),
            "{row}"
        );
        assert!(row.contains('┬'), "one frame: {row}");

        let narrow = screen(&app, 80, 30);
        let row = narrow.lines().nth(1).unwrap_or_default();
        assert!(row.contains("Worktrees"), "{row}");
        assert!(
            narrow
                .lines()
                .skip(2)
                .any(|l| l.contains("├") && l.contains("Details")),
            "detail below the list"
        );
    }

    #[test]
    fn truncate_helpers() {
        assert_eq!(truncate("hello", 10), "hello");
        assert_eq!(truncate("hello world", 6), "hello…");
        assert_eq!(truncate("hello", 0), "");
        assert_eq!(truncate("日本語テキスト", 5), "日本…");
        assert_eq!(truncate_start("/a/b/c/d", 5), "…/c/d");
        assert_eq!(truncate_start("abc", 3), "abc");
        assert_eq!(truncate_start("abc", 0), "");
    }

    #[test]
    fn display_path_abbreviates_home() {
        let home = Path::new("/home/u");
        assert_eq!(display_path(Path::new("/home/u/x/y"), Some(home)), "~/x/y");
        assert_eq!(display_path(Path::new("/home/u"), Some(home)), "~");
        assert_eq!(display_path(Path::new("/srv/x"), Some(home)), "/srv/x");
        assert_eq!(display_path(Path::new("/srv/x"), None), "/srv/x");
    }

    #[test]
    fn badges() {
        let text = |l: &Load<GitSnapshot>| {
            git_badges(l)
                .iter()
                .map(|s| s.content.to_string())
                .collect::<String>()
        };
        assert_eq!(text(&Load::Pending), "⋯");
        assert_eq!(text(&Load::Failed("x".into())), "✗");
        assert_eq!(text(&Load::Ready(GitSnapshot::default())), "✓");
        let app = test_support::app();
        assert_eq!(text(&app.worktrees[1].snapshot), "+1 ~2 ?1 ↑3 ↓1");
        let _ = NOW;
    }

    #[test]
    fn pr_badges_and_details() {
        let mut app = test_support::app();
        app.github.prs.insert(
            "feat/login".into(),
            crate::github::PullRequest {
                number: 42,
                title: "OAuth login".into(),
                url: "https://github.com/o/r/pull/42".into(),
                state: crate::github::PrState::Open,
                review: Some(crate::github::Review::ChangesRequested),
                checks: crate::github::Checks::Failing,
                branch: "feat/login".into(),
                head_oid: "x".into(),
            },
        );
        app.github.loaded = true;
        let s = screen(&app, 160, 40);
        assert!(s.contains("#42✗"), "{s}");
        assert!(
            s.contains("#42 open · changes requested · ✗ checks failed"),
            "{s}"
        );
        assert!(s.contains("OAuth login"), "{s}");
        assert!(
            s.contains("a sets ● active (PR #42 has changes requested)"),
            "{s}"
        );
    }

    #[test]
    fn review_view_shows_run_and_diff() {
        let mut app = test_support::app_with_claude();
        app.mode = test_support::all_modes()
            .into_iter()
            .find(|m| matches!(m, Mode::Review(v) if matches!(v.diff, Load::Ready(_)) && v.scroll == 0))
            .unwrap();
        let s = screen(&app, 200, 50);
        assert!(s.contains("Review 2/2 feat/login"), "{s}");
        assert!(
            s.contains("Make the login flow handle expired"),
            "prompt: {s}"
        );
        assert!(
            s.contains("vs main · 1 file +1 −1 · 1 commit · 1 untracked"),
            "{s}"
        );
        assert!(s.contains("Handle expired refresh tokens"), "{s}");
        assert!(s.contains("src/token_cache.rs  untracked"), "{s}");
        assert!(s.contains("+fn refresh() -> Result<Token> {}"), "{s}");
        assert!(s.contains("a merge"), "accept merges without a remote: {s}");
        app.has_remote = true;
        assert!(screen(&app, 120, 40).contains("a publish PR"));
        assert!(
            screen(&app, 60, 20).contains("a publish PR"),
            "accept fits first"
        );
    }

    #[test]
    fn review_view_lists_changed_entities() {
        let mut app = test_support::app_with_claude();
        app.mode = test_support::all_modes()
            .into_iter()
            .find(|m| matches!(m, Mode::Review(v) if matches!(v.diff, Load::Ready(_)) && v.scroll == 0))
            .unwrap();
        let s = screen(&app, 120, 40);
        for needle in [
            "Entities ─",
            "+1 ~2 · 1 cosmetic",
            "├─ ~ function refresh  L1",
            "└─ + struct TokenCache",
            "+1",
            "~2",
            "1 cosmetic",
            "function refresh",
            "L1",
            "logo.png  binary",
            "struct TokenCache",
            "Cargo.lock",
            "~4 regions",
        ] {
            assert!(s.contains(needle), "{needle}: {s}");
        }
    }

    #[test]
    fn review_marks_the_selection_and_tints_whole_diff_lines() {
        let mut app = test_support::app_with_claude();
        app.mode = review_mode(test_support::review_selected(3));
        let s = screen(&app, 120, 40);
        assert!(s.contains("▌ ├─ ~ function refresh"), "{s}");

        let buf = theme::with_theme(theme::Theme::Dark, || test_support::render(&app, 120, 40));
        let text = test_support::text(&buf);
        let row = text
            .lines()
            .position(|l| l.contains("+fn refresh() -> Result<Token> {}"))
            .and_then(|y| u16::try_from(y).ok())
            .expect("added line on screen");
        let right_edge = buf[(118, row)].bg;
        assert!(
            matches!(right_edge, ratatui::style::Color::Rgb(..)),
            "tint reaches the pane edge: {right_edge:?}"
        );
    }

    #[test]
    fn selected_entity_lines_are_barred_and_the_rest_muted() {
        let mut app = test_support::app_with_claude();
        app.mode = review_mode(test_support::review_selected(3));
        let s = screen(&app, 120, 40);
        assert!(s.contains("│▌+fn refresh() -> Result<Token> {}"), "{s}");
        assert!(s.contains("│ -fn refresh() {}"), "{s}");

        let buf = theme::with_theme(theme::Theme::Dark, || test_support::render(&app, 120, 40));
        // Colour of the first cell of `needle` on screen; every glyph here is
        // one column wide.
        let text = test_support::text(&buf);
        let fg_of = |needle: &str| {
            let (y, row) = text
                .lines()
                .enumerate()
                .find(|(_, l)| l.contains(needle))
                .expect(needle);
            let x = row[..row.find(needle).expect(needle)].chars().count();
            buf[(u16::try_from(x).unwrap(), u16::try_from(y).unwrap())].fg
        };
        let muted = theme::with_theme(theme::Theme::Dark, theme::dim)
            .fg
            .expect("muted colour");
        assert_eq!(fg_of("-fn refresh() {}"), muted, "outside the entity");
        assert_ne!(fg_of("+fn refresh() -> Result"), muted, "inside the entity");

        app.mode = review_mode(test_support::review_selected(2));
        let s = screen(&app, 120, 40);
        assert_eq!(
            s.matches('▌').count(),
            1,
            "a file has no focus, only its row bar: {s}"
        );
    }

    fn review_mode(view: crate::app::ReviewView) -> Mode {
        Mode::Review(view)
    }

    #[test]
    fn diff_pane_scrolls_the_line_diff_and_clamps() {
        let mut app = test_support::app_with_claude();
        let mut diff = test_support::review_diff();
        diff.patch = (0..100).map(|i| format!("+line {i}")).collect();
        diff.truncated = true;
        let view = |scroll| {
            review_mode(crate::app::ReviewView {
                scroll,
                ..test_support::review_selected(3)
            })
        };
        let whole = |scroll| {
            let mut v = test_support::review_selected(0);
            v.diff = Load::Ready(diff.clone());
            v.selected = None;
            v.excerpt = None;
            v.scroll = scroll;
            review_mode(v)
        };
        app.mode = whole(0);
        let top = screen(&app, 80, 30);
        assert!(
            top.contains("+line 0") && !top.contains("+line 99"),
            "{top}"
        );

        app.mode = whole(60);
        let mid = screen(&app, 80, 30);
        assert!(mid.contains("prompt"), "the summary pane stays put: {mid}");
        assert!(
            mid.contains("+line 60") && !mid.contains("+line 59"),
            "{mid}"
        );

        app.mode = whole(10_000);
        let end = screen(&app, 80, 30);
        assert!(end.contains("+line 99"), "{end}");
        assert!(end.contains("diff truncated"), "{end}");

        app.mode = view(10_000);
        let s = screen(&app, 80, 30);
        assert!(
            s.contains("+fn refresh() -> Result<Token> {}"),
            "clamped excerpt: {s}"
        );
    }

    #[test]
    fn review_view_has_summary_and_diff_panes() {
        let mut app = test_support::app_with_claude();
        app.mode = review_mode(crate::app::ReviewView {
            selected: None,
            excerpt: None,
            ..test_support::review_selected(0)
        });
        let s = screen(&app, 120, 40);
        for needle in [
            "Review 2/2 feat/login",
            "line diff",
            "src/token_cache.rs  untracked",
            "+fn refresh() -> Result<Token> {}",
        ] {
            assert!(s.contains(needle), "{needle}: {s}");
        }
    }

    #[test]
    fn selecting_an_entity_titles_the_diff_pane() {
        let mut app = test_support::app_with_claude();
        app.mode = review_mode(test_support::review_selected(3));
        let s = screen(&app, 120, 40);
        assert!(s.contains("src/auth.rs · function refresh"), "{s}");
        assert!(s.contains("+fn refresh() -> Result<Token> {}"), "{s}");
        app.mode = review_mode(test_support::review_selected(2));
        let s = screen(&app, 120, 40);
        assert!(s.contains(" src/auth.rs "), "{s}");
        assert!(!s.contains("line diff"), "{s}");
    }

    #[test]
    fn an_entity_past_the_cap_points_to_the_editor() {
        let mut app = test_support::app_with_claude();
        let mut view = test_support::review_selected(6);
        view.excerpt = Some(crate::review::Excerpt::default());
        app.mode = review_mode(view.clone());
        assert!(
            screen(&app, 120, 40).contains("no line diff for this entry"),
            "{}",
            screen(&app, 120, 40)
        );
        if let Load::Ready(diff) = &mut view.diff {
            diff.truncated = true;
        }
        app.mode = review_mode(view);
        let s = screen(&app, 120, 40);
        assert!(
            s.contains("beyond the truncated diff — o opens the worktree in your editor"),
            "{s}"
        );
    }

    #[test]
    fn summary_pane_follows_the_selection() {
        let mut app = test_support::app_with_claude();
        let mut diff = test_support::review_diff();
        diff.semantic.entities = (0..40)
            .map(|i| crate::semantic::EntityDiff {
                name: format!("entity_{i:02}"),
                ..diff.semantic.entities[0].clone()
            })
            .collect();
        let rows = diff.semantic.rows();
        let last = rows
            .iter()
            .position(|r| *r == crate::semantic::SummaryRow::Entity(39))
            .unwrap();
        let excerpt = crate::review::excerpt(&diff, rows[last]);
        let mut view = test_support::review_selected(0);
        view.diff = Load::Ready(diff);
        view.selected = Some(last);
        view.excerpt = Some(excerpt);
        app.mode = review_mode(view);
        let s = screen(&app, 60, 20);
        assert!(s.contains("entity_39"), "{s}");
    }

    #[test]
    fn review_panes_map_clicks_and_wheel() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        use crate::app::{ReviewMouse, ReviewView};
        let mouse = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let draw_at = |app: &App, ui: &mut UiState, w, h| {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal.draw(|f| draw(f, app, ui)).unwrap();
        };
        let mut app = test_support::app_with_claude();
        app.mode = Mode::Review(ReviewView {
            selected: None,
            excerpt: None,
            ..test_support::review_selected(0)
        });
        let mut ui = UiState::default();
        draw_at(&app, &mut ui, 120, 40);
        let p = &mut ui.review;
        let row_y =
            |p: &ReviewPanes, line: usize| p.summary.y + u16::try_from(line - p.offset).unwrap();
        let x = p.summary.x + 2;
        let first = row_y(p, p.first_row);
        assert_eq!(
            p.mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, first)),
            Some(ReviewMouse::Select(0))
        );
        let commit = row_y(p, p.first_row - 2);
        assert_eq!(
            p.mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, commit)),
            None
        );
        let (dx, dy) = (p.diff.x + 1, p.diff.y + 1);
        assert_eq!(
            p.mouse(mouse(MouseEventKind::ScrollUp, dx, dy)),
            Some(ReviewMouse::ScrollDiffTo(0))
        );

        // Scrolled far past the end: the wheel works from what is shown.
        let mut long = test_support::review_diff();
        long.patch = (0..100).map(|i| format!("+line {i}")).collect();
        let mut view = test_support::review_selected(0);
        view.diff = Load::Ready(long);
        view.selected = None;
        view.excerpt = None;
        view.scroll = 10_000;
        app.mode = Mode::Review(view);
        let mut ui = UiState::default();
        draw_at(&app, &mut ui, 120, 40);
        let p = &mut ui.review;
        let end = 100 - usize::from(p.diff.height);
        let (dx, dy) = (p.diff.x + 1, p.diff.y + 1);
        assert_eq!(
            p.mouse(mouse(MouseEventKind::ScrollDown, dx, dy)),
            Some(ReviewMouse::ScrollDiffTo(end))
        );
        assert_eq!(
            p.mouse(mouse(MouseEventKind::ScrollUp, dx, dy)),
            Some(ReviewMouse::ScrollDiffTo(end - 3))
        );

        let mut diff = test_support::review_diff();
        diff.semantic.entities = (0..40)
            .map(|i| crate::semantic::EntityDiff {
                name: format!("entity_{i:02}"),
                ..diff.semantic.entities[0].clone()
            })
            .collect();
        let mut view = test_support::review_selected(0);
        view.diff = Load::Ready(diff);
        view.selected = None;
        view.excerpt = None;
        app.mode = Mode::Review(view);
        let mut ui = UiState::default();
        draw_at(&app, &mut ui, 60, 20);
        let p = &mut ui.review;
        let before = p.offset;
        let (sx, sy) = (p.summary.x + 1, p.summary.y + 1);
        assert_eq!(p.mouse(mouse(MouseEventKind::ScrollDown, sx, sy)), None);
        assert_eq!(p.offset, before + 3);
    }

    #[test]
    fn merge_dialog_lists_targets_style_and_warnings() {
        let mut app = test_support::app();
        app.mode = Mode::MergeInto(test_support::merge_form());
        let s = screen(&app, 120, 40);
        assert!(s.contains("Merge feat/login into:"), "{s}");
        assert!(s.contains("docs/readme"), "{s}");
        assert!(s.contains("uncommitted changes"), "{s}");
        assert!(s.contains("merge commit (--no-ff)"), "{s}");
        assert!(
            s.contains("Merge feat/login: Implement the OAuth login flow"),
            "{s}"
        );
        assert!(
            s.contains("4 uncommitted changes in feat/login will be committed"),
            "{s}"
        );
    }
}

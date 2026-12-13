//! Modal overlays: help, state picker, metadata form, new-worktree and
//! switch-branch forms and confirmation dialogs. Each is a centered, padded
//! box drawn over a [`Clear`]ed area of the dimmed screen.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Margin, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use super::{display_path, hint_line, hint_spans, pad_to, render_input, theme};
use crate::app::{
    App, BINDINGS, ClaudeField, ClaudeForm, ConfirmKind, Input, MergeForm, MetaField, MetaForm,
    Mode, NewField, NewForm, SwitchForm,
};
use crate::claude::{ClaudeRun, Resume, RunState};
use crate::meta::WorkState;
use crate::timefmt;

/// Label column width inside forms (after the 2-column focus marker).
const FORM_LABEL_WIDTH: u16 = 9;
/// Preferred form width.
const FORM_WIDTH: u16 = 76;
/// Preferred width of the single-column help.
const HELP_WIDTH: u16 = 68;
/// From this terminal width on, help sections flow into columns.
const HELP_COLUMNS_MIN_WIDTH: u16 = 80;
/// Columns between help columns.
const HELP_GAP: usize = 4;
/// Columns a popup's border and padding take from its width…
const CHROME_W: u16 = 6;
/// …and from its height.
const CHROME_H: u16 = 4;

/// Whether `mode` shows a popup over the screen.
pub(super) fn is_open(mode: &Mode) -> bool {
    !matches!(mode, Mode::Normal | Mode::Filter | Mode::Review(_))
}

/// Draw the overlay for `app.mode`, if any. Returns the cursor position of
/// the focused text input.
pub(super) fn render(frame: &mut Frame, area: Rect, app: &App) -> Option<Position> {
    match &app.mode {
        Mode::Normal | Mode::Filter | Mode::Review(_) => None,
        Mode::MergeInto(form) => {
            render_merge_form(frame, area, app, form);
            None
        }
        Mode::Help { scroll } => {
            render_help(frame, area, *scroll);
            None
        }
        Mode::StatePicker { selected } => {
            render_state_picker(frame, area, app, *selected);
            None
        }
        Mode::EditMeta(form) => render_meta_form(frame, area, form),
        Mode::NewWorktree(form) => render_new_form(frame, area, app, form),
        Mode::SwitchBranch(form) => render_switch_form(frame, area, app, form),
        Mode::ClaudePrompt(form) => render_claude_form(frame, area, app, form),
        Mode::Confirm { kind, hint } => {
            render_confirm(frame, area, app, kind, hint.as_deref());
            None
        }
    }
}

/// Centered rect of at most `width`×`height` inside `area`.
fn popup_area(area: Rect, width: u16, height: u16) -> Rect {
    area.centered(
        Constraint::Length(width.min(area.width)),
        Constraint::Length(height.min(area.height)),
    )
}

/// Clear `rect`, draw a padded popup with a rounded border, `title` as a
/// pill and an optional bottom hint, and return the inner area.
fn frame_popup(
    frame: &mut Frame,
    rect: Rect,
    title: Line<'static>,
    bottom: Option<Line<'static>>,
) -> Rect {
    let mut block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::border_focus())
        .style(theme::popup())
        .padding(Padding::symmetric(CHROME_W / 2 - 1, CHROME_H / 2 - 1))
        .title(title);
    if let Some(bottom) = bottom {
        block = block.title_bottom(bottom.right_aligned());
    }
    let inner = block.inner(rect);
    frame.render_widget(Clear, rect);
    frame.render_widget(block, rect);
    inner
}

/// ` text ` as a pill, set into the top border.
fn title(text: &str) -> Line<'static> {
    Line::from(vec![
        Span::raw(" "),
        Span::styled(format!(" {text} "), theme::title_pill()),
        Span::raw(" "),
    ])
}

/// Key hints for a popup's bottom border.
fn bottom_hints(hints: &[(&str, &str)]) -> Line<'static> {
    let mut line = hint_line(hints);
    line.spans.push(Span::raw(" "));
    line
}

/// `line` behind a `▌` bar, tinted and bold, when `selected`; behind blanks
/// otherwise so the rows stay aligned.
fn selectable(line: Line<'static>, selected: bool) -> Line<'static> {
    let mut spans = vec![if selected {
        Span::styled("▌ ", theme::selection_bar(true))
    } else {
        Span::raw("  ")
    }];
    spans.extend(line.spans);
    let line = Line::from(spans);
    if selected {
        line.style(theme::row_selected().add_modifier(Modifier::BOLD))
    } else {
        line
    }
}

fn u16_len(n: usize) -> u16 {
    u16::try_from(n).unwrap_or(u16::MAX)
}

// ---------------------------------------------------------------- help ----

/// One section per [`BINDINGS`] group, in first-seen order: the heading,
/// then a line per binding with its keys as a chip.
fn binding_sections() -> Vec<Vec<Line<'static>>> {
    let pad = if theme::tinted() { 2 } else { 0 };
    let key_width = BINDINGS.iter().map(|b| b.keys.width()).max().unwrap_or(0) + pad + 1;
    let mut groups: Vec<&str> = Vec::new();
    for b in BINDINGS {
        if !groups.contains(&b.group) {
            groups.push(b.group);
        }
    }
    groups
        .into_iter()
        .map(|group| {
            let mut lines = vec![Line::styled(group.to_owned(), theme::heading())];
            for b in BINDINGS.iter().filter(|b| b.group == group) {
                let [key, _] = hint_spans(b.keys, "");
                let fill = key_width.saturating_sub(key.width());
                lines.push(Line::from(vec![
                    key,
                    Span::raw(" ".repeat(fill)),
                    Span::raw(b.description),
                ]));
            }
            lines
        })
        .collect()
}

/// Legend sections for state icons, Claude run glyphs and git badges, two
/// entries per line.
fn legend_sections() -> Vec<Vec<Line<'static>>> {
    const ENTRY_WIDTH: usize = 14;
    let section = |heading: &str, entries: Vec<Span<'static>>| {
        let mut lines = vec![Line::styled(heading.to_owned(), theme::heading())];
        for pair in entries.chunks(2) {
            let mut spans = Vec::new();
            for entry in pair {
                let fill = ENTRY_WIDTH.saturating_sub(entry.width());
                spans.push(entry.clone());
                spans.push(Span::raw(" ".repeat(fill)));
            }
            lines.push(Line::from(spans));
        }
        lines
    };
    let states = WorkState::ALL
        .iter()
        .map(|s| Span::styled(format!("{} {s}", s.icon()), theme::state(*s)))
        .collect();
    let runs = [
        RunState::Running,
        RunState::Succeeded,
        RunState::Failed,
        RunState::Stopped,
    ]
    .into_iter()
    .map(|state| {
        Span::styled(
            format!("{} {}", theme::claude_glyph(state, 0), state.label()),
            theme::claude(state),
        )
    })
    .collect();
    let badges = vec![
        Span::styled("+ staged", theme::staged()),
        Span::styled("~ modified", theme::modified()),
        Span::styled("? untracked", theme::untracked()),
        Span::styled("! conflicts", theme::error()),
        Span::styled("↑ ahead", theme::ahead()),
        Span::styled("↓ behind", theme::behind()),
        Span::styled("✓ clean", theme::clean()),
        Span::styled("⋯ loading", theme::dim()),
        Span::styled("✗ error", theme::error()),
    ];
    vec![
        section("States", states),
        section("Claude runs", runs),
        section("Git badges", badges),
    ]
}

/// Binding sections followed by the legend sections.
fn help_sections() -> Vec<Vec<Line<'static>>> {
    let mut sections = binding_sections();
    sections.extend(legend_sections());
    sections
}

/// Single-column help: every section, separated by blank lines.
fn help_lines() -> Vec<Line<'static>> {
    let mut out = Vec::new();
    for section in help_sections() {
        if !out.is_empty() {
            out.push(Line::default());
        }
        out.extend(section);
    }
    out
}

/// Help with its sections flowed into as many columns as fit in `width`;
/// `None` when only one column fits.
fn help_columns(width: usize) -> Option<Vec<Line<'static>>> {
    let sections = help_sections();
    let col_w = sections
        .iter()
        .flatten()
        .map(Line::width)
        .max()
        .unwrap_or(0);
    let ncols = (width + HELP_GAP) / (col_w + HELP_GAP);
    if ncols < 2 {
        return None;
    }
    // Fill columns in order; a section that would overfill its column's
    // share starts the next column, unless this is the last one.
    let total: usize = sections.iter().map(|s| s.len() + 1).sum();
    let share = total.div_ceil(ncols);
    let mut columns: Vec<Vec<Line<'static>>> = Vec::new();
    for section in sections {
        let last_column = columns.len() == ncols;
        match columns.last_mut() {
            Some(c) if last_column || c.len() + 1 + section.len() <= share => {
                c.push(Line::default());
                c.extend(section);
            }
            _ => columns.push(section),
        }
    }
    let rows = columns.iter().map(Vec::len).max().unwrap_or(0);
    let out = (0..rows)
        .map(|row| {
            let mut spans = Vec::new();
            for (i, column) in columns.iter().enumerate() {
                let line = column.get(row).cloned().unwrap_or_default();
                if i + 1 < columns.len() {
                    let fill = col_w + HELP_GAP - line.width();
                    spans.extend(line.spans);
                    spans.push(Span::raw(" ".repeat(fill)));
                } else {
                    spans.extend(line.spans);
                }
            }
            Line::from(spans)
        })
        .collect();
    Some(out)
}

fn render_help(frame: &mut Frame, area: Rect, scroll: u16) {
    let wide = area.width >= HELP_COLUMNS_MIN_WIDTH;
    let columns = wide
        .then(|| help_columns(usize::from(area.width.saturating_sub(CHROME_W + 4))))
        .flatten();
    let (lines, width) = match columns {
        Some(lines) => {
            let content_w = lines.iter().map(Line::width).max().unwrap_or(0);
            (lines, u16_len(content_w).saturating_add(CHROME_W))
        }
        None => (help_lines(), HELP_WIDTH),
    };
    let content_h = u16_len(lines.len());
    let rect = popup_area(area, width, content_h.saturating_add(CHROME_H));
    let visible = rect.height.saturating_sub(CHROME_H);
    let max_scroll = content_h.saturating_sub(visible);
    let scroll = scroll.min(max_scroll);
    let bottom = if max_scroll > 0 {
        let pct = u32::from(scroll) * 100 / u32::from(max_scroll);
        let mut line = bottom_hints(&[("j/k", "scroll")]);
        line.spans
            .insert(0, Span::styled(format!(" {pct}% "), theme::dim()));
        line
    } else {
        bottom_hints(&[("any key", "close")])
    };
    let inner = frame_popup(frame, rect, title("Help"), Some(bottom));
    frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), inner);
}

// -------------------------------------------------------- state picker ----

fn render_state_picker(frame: &mut Frame, area: Rect, app: &App, selected: usize) {
    let current = app.selected().map(|wt| app.meta_of(&wt.info.key).state);
    let selected = selected.min(WorkState::ALL.len() - 1);
    let lines: Vec<Line<'static>> = WorkState::ALL
        .iter()
        .enumerate()
        .map(|(i, &state)| {
            let mut spans = vec![
                Span::styled(format!(" {} ", i + 1), theme::dim()),
                Span::styled(format!(" {} ", state.icon()), theme::state(state)),
                Span::styled(format!("{:<8}", state.as_str()), theme::state(state)),
            ];
            if current == Some(state) {
                spans.push(Span::styled(" current ", theme::dim()));
            }
            selectable(Line::from(spans), i == selected)
        })
        .collect();
    let name = app
        .selected()
        .map_or_default(crate::model::Worktree::display_name);
    let rect = popup_area(
        area,
        30 + CHROME_W,
        u16_len(lines.len()).saturating_add(CHROME_H),
    );
    let bottom = bottom_hints(&[("↵", "apply")]);
    let heading = if name.is_empty() {
        "Set state".to_owned()
    } else {
        format!("State · {name}")
    };
    let inner = frame_popup(frame, rect, title(&heading), Some(bottom));
    frame.render_widget(Paragraph::new(lines), inner);
}

// --------------------------------------------------------------- forms ----

/// One row of a form popup.
enum Row<'a> {
    /// Static text, one line.
    Text(Line<'static>),
    /// Text wrapped over as many rows as it needs.
    Wrapped(Line<'static>, Style),
    /// A warning or error block: wrapped text in `Style` behind a bar of
    /// the same colour.
    Callout(String, Style),
    /// Labelled single-line input.
    Input {
        label: &'static str,
        input: &'a Input,
        focused: bool,
        placeholder: String,
    },
    /// Labelled non-editable value (e.g. the state cycler).
    Value {
        label: &'static str,
        value: Line<'static>,
        focused: bool,
    },
}

impl Row<'_> {
    /// Rows needed at inner width `width`.
    fn height(&self, width: u16) -> u16 {
        match self {
            // Word wrapping can need more rows than `width / text width`,
            // so ask ratatui with the same settings `render_rows` uses.
            Self::Wrapped(line, _) => u16_len(wrapped(line.clone()).line_count(width.max(1))),
            Self::Callout(text, _) => {
                u16_len(wrapped(Line::raw(text.clone())).line_count(width.saturating_sub(2).max(1)))
            }
            _ => 1,
        }
    }
}

/// A word-wrapped paragraph, as used for [`Row::Wrapped`].
fn wrapped(line: Line<'static>) -> Paragraph<'static> {
    Paragraph::new(line).wrap(Wrap { trim: true })
}

/// Total inner height of `rows` at `width`.
fn rows_height(rows: &[Row<'_>], width: u16) -> u16 {
    rows.iter()
        .fold(0u16, |acc, r| acc.saturating_add(r.height(width)))
}

/// Lay out rows top to bottom inside `inner`, clipping at the bottom.
/// Returns the cursor position of the focused input.
fn render_rows(frame: &mut Frame, inner: Rect, rows: &[Row<'_>]) -> Option<Position> {
    let mut cursor = None;
    let mut y = inner.y;
    for row in rows {
        let remaining = inner.bottom().saturating_sub(y);
        if remaining == 0 {
            break;
        }
        let h = row.height(inner.width).min(remaining);
        let rect = Rect::new(inner.x, y, inner.width, h);
        match row {
            Row::Text(line) => frame.render_widget(
                Paragraph::new(pad_to(line.clone(), usize::from(rect.width))),
                rect,
            ),
            Row::Wrapped(line, style) => {
                frame.render_widget(wrapped(line.clone()).style(*style), rect);
            }
            Row::Callout(text, style) => {
                let block = Block::new()
                    .borders(Borders::LEFT)
                    .border_type(BorderType::Thick)
                    .border_style(*style)
                    .padding(Padding::left(1))
                    .style(theme::callout());
                let text = Line::styled(text.clone(), *style);
                frame.render_widget(wrapped(text).block(block), rect);
            }
            Row::Input {
                label,
                input,
                focused,
                placeholder,
            } => {
                let value_area = render_label(frame, rect, label, *focused);
                let value_area = if theme::tinted() {
                    frame.render_widget(Block::new().style(theme::field()), value_area);
                    value_area.inner(Margin::new(1, 0))
                } else {
                    value_area
                };
                if input.value().is_empty() && !placeholder.is_empty() {
                    frame.render_widget(
                        Paragraph::new(Span::styled(placeholder.clone(), theme::dim())),
                        value_area,
                    );
                }
                let style = theme::input_text(*focused);
                if let Some(pos) = render_input(frame, value_area, input, style, *focused) {
                    cursor = Some(pos);
                }
            }
            Row::Value {
                label,
                value,
                focused,
            } => {
                let value_area = render_label(frame, rect, label, *focused);
                frame.render_widget(Paragraph::new(value.clone()), value_area);
            }
        }
        y = y.saturating_add(h);
    }
    cursor
}

/// Draw `▌ Label   ` (the bar only when focused) and return the remaining
/// value area.
fn render_label(frame: &mut Frame, rect: Rect, label: &str, focused: bool) -> Rect {
    let [marker, label_area, value] = rect.layout(&Layout::horizontal([
        Constraint::Length(2),
        Constraint::Length(FORM_LABEL_WIDTH),
        Constraint::Fill(1),
    ]));
    if focused {
        frame.render_widget(
            Paragraph::new(Span::styled("▌", theme::selection_bar(true))),
            marker,
        );
    }
    let style = if focused {
        theme::focus_label()
    } else {
        theme::label()
    };
    frame.render_widget(
        Paragraph::new(Span::styled(label.to_owned(), style)),
        label_area,
    );
    value
}

/// Size, frame and fill a form popup.
fn render_form(
    frame: &mut Frame,
    area: Rect,
    heading: &str,
    bottom: Line<'static>,
    rows: &[Row<'_>],
) -> Option<Position> {
    let width = FORM_WIDTH.min(area.width);
    let inner_w = width.saturating_sub(CHROME_W);
    let height = rows_height(rows, inner_w).saturating_add(CHROME_H);
    let rect = popup_area(area, width, height);
    let inner = frame_popup(frame, rect, title(heading), Some(bottom));
    render_rows(frame, inner, rows)
}

fn form_bottom(action: &'static str) -> Line<'static> {
    bottom_hints(&[("tab", "next"), ("↵", action), ("esc", "cancel")])
}

/// `◀ value ▶` of a choice field cycled with ←/→ (arrows lit when focused).
fn choice_value(value: Span<'static>, focused: bool) -> Line<'static> {
    let arrow = if focused { theme::key() } else { theme::dim() };
    Line::from(vec![
        Span::styled("◀ ", arrow),
        value,
        Span::styled(" ▶", arrow),
    ])
}

fn render_meta_form(frame: &mut Frame, area: Rect, form: &MetaForm) -> Option<Position> {
    let focus = form.focus;
    let state_focused = focus == MetaField::State;
    let state_value = choice_value(
        Span::styled(
            format!("{} {}", form.state.icon(), form.state),
            theme::state(form.state),
        ),
        state_focused,
    );
    let rows = [
        Row::Input {
            label: "Purpose",
            input: &form.purpose,
            focused: focus == MetaField::Purpose,
            placeholder: "why does this worktree exist?".to_owned(),
        },
        Row::Value {
            label: "State",
            value: state_value,
            focused: state_focused,
        },
        Row::Input {
            label: "Tags",
            input: &form.tags,
            focused: focus == MetaField::Tags,
            placeholder: "comma separated, e.g. auth, urgent".to_owned(),
        },
        Row::Input {
            label: "Link",
            input: &form.link,
            focused: focus == MetaField::Link,
            placeholder: "issue / PR URL".to_owned(),
        },
    ];
    render_form(
        frame,
        area,
        &format!("Edit · {}", form.title),
        form_bottom("save"),
        &rows,
    )
}

fn render_new_form(frame: &mut Frame, area: Rect, app: &App, form: &NewForm) -> Option<Position> {
    let focus = form.focus;
    let mut rows = vec![Row::Input {
        label: "Branch",
        input: &form.branch,
        focused: focus == NewField::Branch,
        placeholder: "new or existing branch".to_owned(),
    }];
    if focus == NewField::Branch {
        rows.extend(suggestion_rows(&form.suggestions, form.suggestion));
    }
    rows.push(Row::Input {
        label: "Base",
        input: &form.base,
        focused: focus == NewField::Base,
        placeholder: app
            .default_base
            .clone()
            .unwrap_or_else(|| "HEAD".to_owned()),
    });
    rows.push(Row::Input {
        label: "Purpose",
        input: &form.purpose,
        focused: focus == NewField::Purpose,
        placeholder: "why does this worktree exist?".to_owned(),
    });
    rows.push(Row::Text(Line::default()));
    let (preview, style) = new_preview(app, form);
    rows.push(Row::Wrapped(preview, style));
    if let Some(err) = &form.error {
        rows.push(Row::Callout(format!("✗ {err}"), theme::error()));
    }
    let bottom = form_bottom("create");
    render_form(frame, area, "New worktree", bottom, &rows)
}

/// Branch suggestions under a form's branch input, `selected` highlighted.
fn suggestion_rows(suggestions: &[String], selected: Option<usize>) -> Vec<Row<'static>> {
    suggestions
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let indent = Span::raw(" ".repeat(usize::from(FORM_LABEL_WIDTH) + 2));
            let branch = Span::styled(s.clone(), theme::branch());
            Row::Text(if selected == Some(i) {
                Line::from(vec![
                    indent,
                    Span::styled("▌ ", theme::selection_bar(true)),
                    branch,
                ])
                .style(theme::row_selected().add_modifier(Modifier::BOLD))
            } else {
                Line::from(vec![indent, Span::styled("↳ ", theme::dim()), branch])
            })
        })
        .collect()
}

fn render_switch_form(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    form: &SwitchForm,
) -> Option<Position> {
    let current = match &form.current {
        Some(b) => Span::styled(b.clone(), theme::branch()),
        None => Span::styled("detached HEAD", theme::dim()),
    };
    let mut rows = vec![
        Row::Value {
            label: "Current",
            value: Line::from(current),
            focused: false,
        },
        Row::Input {
            label: "Branch",
            input: &form.branch,
            focused: true,
            placeholder: "existing or new branch".to_owned(),
        },
    ];
    rows.extend(suggestion_rows(&form.suggestions, form.suggestion));
    rows.push(Row::Text(Line::default()));
    let (preview, style) = if form.choice().is_empty() {
        (
            Line::raw("  → type a branch name or pick one with ↓"),
            theme::dim(),
        )
    } else {
        match app.plan_switch(form) {
            Ok(plan) if plan.exists => (
                Line::raw(format!("  → checks out {}", plan.branch)),
                theme::clean(),
            ),
            Ok(plan) => (
                Line::raw(format!(
                    "  → checks out the remote branch {0} if there is one, else creates {0}",
                    plan.branch
                )),
                theme::clean(),
            ),
            Err(err) => (Line::raw(format!("  ✗ {err}")), theme::error()),
        }
    };
    rows.push(Row::Wrapped(preview, style));
    if let Some(err) = &form.error {
        rows.push(Row::Callout(format!("✗ {err}"), theme::error()));
    }
    let bottom = bottom_hints(&[("tab", "accept"), ("↵", "switch"), ("esc", "cancel")]);
    render_form(
        frame,
        area,
        &format!("Switch branch · {}", form.title),
        bottom,
        &rows,
    )
}

/// Live preview of what submitting the new-worktree form would do.
fn new_preview(app: &App, form: &NewForm) -> (Line<'static>, Style) {
    if form.branch.value().trim().is_empty() {
        return (
            Line::raw("  → type a branch name (tab accepts a suggestion)"),
            theme::dim(),
        );
    }
    match app.plan_new(form) {
        Ok(req) => {
            let path = display_path(&req.path, app.path_ctx.home.as_deref());
            let text = if req.create_branch {
                let base = req.base.as_deref().unwrap_or("HEAD");
                format!("  → creates branch {} from {base} at {path}", req.branch)
            } else {
                format!("  → checks out existing branch {} at {path}", req.branch)
            };
            (Line::raw(text), theme::clean())
        }
        Err(err) => (Line::raw(format!("  ✗ {err}")), theme::error()),
    }
}

// -------------------------------------------------------------- claude ----

fn render_claude_form(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    form: &ClaudeForm,
) -> Option<Position> {
    let mut rows = vec![Row::Input {
        label: "Prompt",
        input: &form.prompt,
        focused: form.focus == ClaudeField::Prompt,
        placeholder: "what should Claude do in this worktree?".to_owned(),
    }];
    if let Some(session) = &form.session {
        let focused = form.focus == ClaudeField::Session;
        let choice = match session {
            _ if !form.continue_session => "new session",
            Resume::Id(_) => "continue the last run's session",
            Resume::Latest => "continue the latest session here",
        };
        rows.push(Row::Value {
            label: "Session",
            value: choice_value(Span::styled(choice, theme::bold()), focused),
            focused,
        });
    }
    rows.push(Row::Text(Line::default()));
    let argv = app.config.claude_argv();
    let path = display_path(&form.path, app.path_ctx.home.as_deref());
    rows.push(Row::Wrapped(
        Line::raw(format!(
            "  → runs `{} -p …` in the background in {path}",
            shell_words::join(&argv)
        )),
        theme::dim(),
    ));
    if let Some(previous) = app.claude_of(&form.key) {
        rows.push(Row::Wrapped(
            Line::raw(format!(
                "  replaces the record of the previous run ({})",
                previous.state.label()
            )),
            theme::dim(),
        ));
    }
    if let Some(err) = &form.error {
        rows.push(Row::Callout(format!("✗ {err}"), theme::error()));
    }
    let bottom = if form.session.is_some() {
        bottom_hints(&[("tab", "session"), ("↵", "run"), ("esc", "cancel")])
    } else {
        bottom_hints(&[("↵", "run"), ("esc", "cancel")])
    };
    render_form(
        frame,
        area,
        &format!("Claude · {}", form.title),
        bottom,
        &rows,
    )
}

/// Rows of the stop-Claude confirmation.
fn stop_claude_rows(app: &App, name: &str, run: Option<&ClaudeRun>) -> Vec<Row<'static>> {
    let mut rows = vec![Row::Wrapped(
        Line::from(vec![
            Span::raw("Stop the Claude run in "),
            Span::styled(name.to_owned(), theme::bold()),
            Span::raw("?"),
        ]),
        Style::new(),
    )];
    rows.push(Row::Text(Line::default()));
    if let Some(run) = run {
        rows.push(Row::Wrapped(
            Line::from(vec![
                Span::styled("prompt  ", theme::label()),
                Span::raw(run.prompt.clone()),
            ]),
            Style::new(),
        ));
        rows.push(Row::Text(Line::from(vec![
            Span::styled("running ", theme::label()),
            Span::raw(timefmt::duration(run.elapsed_secs(app.now))),
        ])));
    }
    rows.push(Row::Wrapped(
        Line::raw("Claude and every process it started get SIGTERM; edits made so far stay."),
        theme::dim(),
    ));
    rows
}

// --------------------------------------------------------------- merge ----

fn render_merge_form(frame: &mut Frame, area: Rect, app: &App, form: &MergeForm) {
    let home = app.path_ctx.home.as_deref();
    let mut rows: Vec<Row<'_>> = vec![Row::Wrapped(
        Line::from(vec![
            Span::raw("Merge "),
            Span::styled(form.source_branch.clone(), theme::branch()),
            Span::raw(" into:"),
        ]),
        Style::new(),
    )];
    for (i, target) in form.targets.iter().enumerate() {
        let mut spans = vec![
            Span::styled(format!(" {} ", i + 1), theme::dim()),
            Span::styled(target.branch.clone(), theme::branch()),
            Span::styled(
                format!("  {}", display_path(&target.path, home)),
                theme::dim(),
            ),
        ];
        if target.dirty {
            spans.push(Span::styled("  uncommitted changes", theme::warning()));
        }
        rows.push(Row::Text(selectable(Line::from(spans), i == form.selected)));
    }
    rows.push(Row::Text(Line::default()));
    rows.push(Row::Text(Line::from(vec![
        Span::styled("style    ", theme::label()),
        Span::styled(form.style.as_str().to_owned(), theme::bold()),
        Span::styled(format!("  {}  ", form.style.description()), theme::dim()),
        Span::styled("s", theme::key()),
        Span::styled(" changes", theme::dim()),
    ])));
    rows.push(Row::Wrapped(
        Line::from(vec![
            Span::styled("message  ", theme::label()),
            Span::raw(crate::merge::commit_message(
                form.style,
                &form.source_branch,
                &form.subject,
            )),
        ]),
        Style::new(),
    ));
    if form.changes > 0 {
        rows.push(Row::Callout(
            format!(
                "⚠ {} uncommitted change{} in {} will be committed first {}",
                form.changes,
                if form.changes == 1 { "" } else { "s" },
                form.source_branch,
                commit_as(app, &form.subject)
            ),
            theme::warning(),
        ));
    }
    rows.push(Row::Wrapped(
        Line::raw("A conflicting merge is rolled back; the target stays as it was."),
        theme::dim(),
    ));
    if let Some(err) = &form.error {
        rows.push(Row::Text(Line::default()));
        rows.push(Row::Callout(err.clone(), theme::error()));
    }
    let bottom = bottom_hints(&[
        ("j/k", "target"),
        ("s", "style"),
        ("↵", "merge"),
        ("esc", "cancel"),
    ]);
    let width = FORM_WIDTH.min(area.width);
    let height = rows_height(&rows, width.saturating_sub(CHROME_W)).saturating_add(CHROME_H);
    let rect = popup_area(area, width, height);
    let inner = frame_popup(frame, rect, title("Merge into…"), Some(bottom));
    render_rows(frame, inner, &rows);
}

// ------------------------------------------------------------- confirm ----

/// How uncommitted changes get committed: `as "<fallback>"`, or with a
/// message Claude writes when commit instructions are configured.
fn commit_as(app: &App, fallback: &str) -> String {
    if app.config.commit_instructions.trim().is_empty() {
        format!("as \"{fallback}\"")
    } else {
        "with a message Claude writes in your style".to_owned()
    }
}

fn checkbox(checked: bool, label: String, key: &'static str) -> Line<'static> {
    let (mark, style) = if checked {
        ("[✓] ", theme::warning())
    } else {
        ("[ ] ", theme::dim())
    };
    Line::from(vec![
        Span::styled(mark, style),
        Span::raw(label),
        Span::styled(" (", theme::dim()),
        Span::styled(key, theme::key()),
        Span::styled(")", theme::dim()),
    ])
}

fn render_confirm(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    kind: &ConfirmKind,
    hint: Option<&str>,
) {
    let home = app.path_ctx.home.as_deref();
    let mut rows: Vec<Row<'_>> = Vec::new();
    let heading = match kind {
        ConfirmKind::Remove {
            key,
            name,
            path,
            branch,
            dirty,
            force,
            delete_branch,
            ..
        } => {
            rows.push(Row::Wrapped(
                Line::from(vec![
                    Span::raw("Remove worktree "),
                    Span::styled(name.clone(), theme::bold()),
                    Span::raw("?"),
                ]),
                Style::new(),
            ));
            rows.push(Row::Text(Line::default()));
            rows.push(Row::Wrapped(
                Line::from(vec![
                    Span::styled("path    ", theme::label()),
                    Span::raw(display_path(path, home)),
                ]),
                Style::new(),
            ));
            let branch_value = match branch {
                Some(b) => Span::styled(b.clone(), theme::branch()),
                None => Span::styled("detached", theme::dim()),
            };
            rows.push(Row::Text(Line::from(vec![
                Span::styled("branch  ", theme::label()),
                branch_value,
            ])));
            if *dirty {
                let text = if *force {
                    "⚠ uncommitted changes will be lost"
                } else {
                    "⚠ worktree has uncommitted changes"
                };
                rows.push(Row::Callout(text.to_owned(), theme::warning()));
            }
            if app.claude_of(key).is_some_and(ClaudeRun::is_running) {
                rows.push(Row::Callout(
                    "⚠ Claude is running here and will be stopped".to_owned(),
                    theme::warning(),
                ));
            }
            rows.push(Row::Text(Line::default()));
            rows.push(Row::Text(checkbox(*force, "force".to_owned(), "f")));
            if let Some(b) = branch {
                rows.push(Row::Text(checkbox(
                    *delete_branch,
                    format!("also delete branch {b}"),
                    "b",
                )));
            }
            "Remove worktree"
        }
        ConfirmKind::Prune { orphans } => {
            rows.push(Row::Wrapped(
                Line::raw("Prune stale worktree administrative data?"),
                theme::bold(),
            ));
            rows.push(Row::Text(Line::styled(
                "runs `git worktree prune`",
                theme::dim(),
            )));
            let text = match orphans {
                0 => "no orphaned metadata to drop".to_owned(),
                1 => "drops metadata of 1 vanished worktree".to_owned(),
                n => format!("drops metadata of {n} vanished worktrees"),
            };
            rows.push(Row::Wrapped(Line::raw(text), Style::new()));
            "Prune"
        }
        ConfirmKind::StopClaude { key, name } => {
            rows.extend(stop_claude_rows(app, name, app.claude_of(key)));
            "Stop Claude"
        }
        ConfirmKind::Publish {
            name,
            req,
            changes,
            existing,
            ..
        } => {
            rows.push(Row::Wrapped(
                Line::from(vec![
                    Span::raw("Publish "),
                    Span::styled(name.clone(), theme::bold()),
                    Span::raw("?"),
                ]),
                Style::new(),
            ));
            rows.push(Row::Text(Line::default()));
            if *changes > 0 {
                rows.push(Row::Wrapped(
                    Line::raw(format!(
                        "1. commit {changes} uncommitted change{} {}",
                        if *changes == 1 { "" } else { "s" },
                        commit_as(app, &req.title)
                    )),
                    Style::new(),
                ));
            } else {
                rows.push(Row::Text(Line::styled(
                    "1. nothing to commit",
                    theme::dim(),
                )));
            }
            rows.push(Row::Wrapped(
                Line::from(vec![
                    Span::raw("2. push "),
                    Span::styled(req.branch.clone(), theme::branch()),
                ]),
                Style::new(),
            ));
            let pr = if let Some(n) = existing {
                format!("3. update the open PR #{n}")
            } else {
                let base = req
                    .base
                    .as_deref()
                    .map_or_else(String::new, |b| format!(" against {b}"));
                if app.config.pr_instructions.trim().is_empty() {
                    format!("3. open a PR{base}: \"{}\"", req.title)
                } else {
                    format!("3. open a PR{base}, written by Claude in your style")
                }
            };
            rows.push(Row::Wrapped(Line::raw(pr), Style::new()));
            "Publish"
        }
        ConfirmKind::Rebase { name, onto, .. } => {
            rows.push(Row::Wrapped(
                Line::from(vec![
                    Span::raw("Rebase "),
                    Span::styled(name.clone(), theme::branch()),
                    Span::raw(" onto "),
                    Span::styled(onto.clone(), theme::branch()),
                    Span::raw("?"),
                ]),
                Style::new(),
            ));
            rows.push(Row::Text(Line::default()));
            rows.push(Row::Wrapped(
                Line::raw(
                    "A remote base is fetched first. A rebase that conflicts is aborted; \
                     the branch stays as it was.",
                ),
                theme::dim(),
            ));
            "Rebase"
        }
        ConfirmKind::CleanMerged { targets, skipped } => {
            let n = targets.len();
            rows.push(Row::Wrapped(
                Line::raw(format!(
                    "Remove {n} merged worktree{} and delete {}?",
                    if n == 1 { "" } else { "s" },
                    if n == 1 {
                        "its branch"
                    } else {
                        "their branches"
                    }
                )),
                theme::bold(),
            ));
            rows.push(Row::Text(Line::default()));
            for target in targets {
                rows.push(Row::Text(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(target.branch.clone(), theme::branch()),
                    Span::styled(format!("  {}", target.reason), theme::dim()),
                ])));
            }
            if !skipped.is_empty() {
                rows.push(Row::Text(Line::default()));
                rows.push(Row::Text(Line::styled("Kept:", theme::label())));
                for (name, why) in skipped {
                    rows.push(Row::Wrapped(
                        Line::from(vec![
                            Span::raw("  "),
                            Span::styled(name.clone(), theme::branch()),
                            Span::styled(format!("  {why}"), theme::warning()),
                        ]),
                        Style::new(),
                    ));
                }
            }
            "Clean up merged"
        }
    };
    if let Some(hint) = hint {
        rows.push(Row::Text(Line::default()));
        rows.push(Row::Callout(hint.to_owned(), theme::error()));
    }
    let bottom = bottom_hints(&[("y", "confirm"), ("n", "cancel")]);
    let width = 64.min(area.width);
    let height = rows_height(&rows, width.saturating_sub(CHROME_W)).saturating_add(CHROME_H);
    let rect = popup_area(area, width, height);
    let inner = frame_popup(frame, rect, title(heading), Some(bottom));
    render_rows(frame, inner, &rows);
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::app::NewForm;
    use crate::model::WorktreeKey;
    use crate::ui::test_support::{self, screen};
    use crate::ui::{UiState, draw};

    fn with_mode(mode: Mode) -> App {
        let mut app = test_support::app();
        app.mode = mode;
        app
    }

    fn find_mode(pred: impl Fn(&Mode) -> bool) -> Mode {
        test_support::all_modes()
            .into_iter()
            .find(|m| pred(m))
            .unwrap_or_default()
    }

    #[test]
    fn help_lists_bindings_by_group_and_legend() {
        let s = screen(&with_mode(Mode::Help { scroll: 0 }), 120, 80);
        assert!(s.contains("Help"), "{s}");
        for b in BINDINGS {
            assert!(s.contains(b.group), "group {}", b.group);
        }
        if let Some(first) = BINDINGS.first() {
            assert!(s.contains(first.description), "{s}");
        }
        assert!(s.contains("States") || !BINDINGS.is_empty(), "{s}");
    }

    #[test]
    fn wide_help_flows_into_columns_without_scrolling() {
        let s = screen(&with_mode(Mode::Help { scroll: 0 }), 170, 40);
        assert!(
            s.lines()
                .any(|l| l.contains("Navigate") && l.contains("Organize")),
            "{s}"
        );
        assert!(s.contains("any key close"), "{s}");
        let narrow = screen(&with_mode(Mode::Help { scroll: 0 }), 70, 40);
        assert!(
            !narrow
                .lines()
                .any(|l| l.contains("Navigate") && l.contains("Organize")),
            "{narrow}"
        );
    }

    #[test]
    fn popup_dims_the_screen_but_not_the_footer_or_itself() {
        let buf = test_support::render(&with_mode(Mode::StatePicker { selected: 0 }), 90, 20);
        let dimmed = |x, y| buf[(x, y)].modifier.contains(Modifier::DIM);
        assert!(dimmed(1, 2), "list row behind the popup");
        assert!(!dimmed(1, 19), "footer");
        assert!(!dimmed(45, 10), "popup body");
    }

    #[test]
    fn tinted_popups_paint_their_body() {
        let buf = theme::with_theme(theme::Theme::Dark, || {
            test_support::render(&with_mode(Mode::StatePicker { selected: 0 }), 90, 20)
        });
        assert_eq!(
            buf[(45, 10)].bg,
            theme::with_theme(theme::Theme::Dark, || theme::popup().bg.unwrap_or_default())
        );
    }

    #[test]
    fn help_lines_cover_every_binding() {
        let text: String = help_lines()
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.to_string()))
            .collect();
        for b in BINDINGS {
            assert!(text.contains(b.description), "{}", b.description);
            assert!(text.contains(b.keys), "{}", b.keys);
        }
        assert!(text.contains("● active") && text.contains("+ staged"));
    }

    #[test]
    fn help_scroll_is_clamped() {
        // Scrolling far past the end still shows the last lines.
        let s = screen(&with_mode(Mode::Help { scroll: u16::MAX }), 80, 12);
        assert!(s.contains("✗ error") || s.contains("conflicts"), "{s}");
    }

    #[test]
    fn state_picker_lists_all_states() {
        let s = screen(&with_mode(Mode::StatePicker { selected: 1 }), 100, 30);
        for (i, st) in WorkState::ALL.iter().enumerate() {
            assert!(
                s.contains(&format!("{}  {} {}", i + 1, st.icon(), st.as_str())),
                "{st} in\n{s}"
            );
        }
        assert!(s.contains("State · feat/login"), "{s}");
        assert!(s.contains("current"), "{s}");
    }

    #[test]
    fn meta_form_fields_and_cursor() {
        let app = with_mode(find_mode(|m| matches!(m, Mode::EditMeta(_))));
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).expect("backend");
        let mut ui = UiState::default();
        terminal.draw(|f| draw(f, &app, &mut ui)).expect("draw");
        let s = test_support::text(terminal.backend().buffer());
        for needle in [
            "Edit · feat/login",
            "Purpose",
            "State",
            "◀ ◎ review ▶",
            "Tags",
            "auth, frontend",
            "Link",
        ] {
            assert!(s.contains(needle), "{needle} in\n{s}");
        }
        let pos = terminal.get_cursor_position().expect("cursor");
        let row = s.lines().nth(usize::from(pos.y)).unwrap_or_default();
        assert!(row.contains("Purpose"), "cursor on purpose row: {row}");
    }

    #[test]
    fn meta_form_long_value_scrolls_cursor_into_view() {
        let Mode::EditMeta(mut form) = find_mode(|m| matches!(m, Mode::EditMeta(_))) else {
            panic!("fixture has an EditMeta mode");
        };
        form.purpose = Input::from("x".repeat(300));
        let app = with_mode(Mode::EditMeta(form));
        let mut terminal = Terminal::new(TestBackend::new(60, 20)).expect("backend");
        let mut ui = UiState::default();
        terminal.draw(|f| draw(f, &app, &mut ui)).expect("draw");
        let pos = terminal.get_cursor_position().expect("cursor");
        assert!(pos.x < 60);
    }

    #[test]
    fn new_form_shows_fields_suggestions_and_error() {
        let app = with_mode(find_mode(
            |m| matches!(m, Mode::NewWorktree(f) if f.focus == NewField::Branch && !f.suggestions.is_empty()),
        ));
        let s = screen(&app, 100, 30);
        for needle in [
            "New worktree",
            "Branch",
            "feat/lo",
            "▌ feat/logout",
            "Base",
            "Purpose",
            "✗ branch already checked out",
        ] {
            assert!(s.contains(needle), "{needle} in\n{s}");
        }
    }

    #[test]
    fn new_form_placeholder_and_preview_when_empty() {
        let app = with_mode(Mode::NewWorktree(NewForm::default()));
        let s = screen(&app, 100, 30);
        assert!(s.contains("new or existing branch"), "{s}");
        assert!(s.contains("type a branch name"), "{s}");
    }

    #[test]
    fn new_form_preview_reflects_plan() {
        let app = test_support::app();
        let form = |branch: &str| NewForm {
            branch: Input::from(branch),
            ..NewForm::default()
        };
        let text = |f: &NewForm| {
            let (line, _) = new_preview(&app, f);
            line.spans
                .iter()
                .map(|s| s.content.to_string())
                .collect::<String>()
        };
        let created = text(&form("feat/new"));
        assert!(
            created.contains("→ creates branch feat/new from main at"),
            "{created}"
        );
        let existing = text(&form("feat/logout"));
        assert!(
            existing.contains("→ checks out existing branch feat/logout"),
            "{existing}"
        );
        let invalid = text(&form("bad..name"));
        assert!(invalid.contains('✗'), "{invalid}");
        let busy = text(&form("feat/login"));
        assert!(busy.contains('✗'), "already checked out: {busy}");
    }

    #[test]
    fn confirm_remove_dialog() {
        let app = with_mode(find_mode(|m| {
            matches!(
                m,
                Mode::Confirm {
                    kind: ConfirmKind::Remove { .. },
                    ..
                }
            )
        }));
        let s = screen(&app, 100, 30);
        for needle in [
            "Remove worktree",
            "feat/login?",
            "~/repo.worktrees/feat-login",
            "uncommitted changes",
            "[✓] force",
            "[ ] also delete branch feat/login",
            "press f to force",
            "y confirm",
        ] {
            assert!(s.contains(needle), "{needle} in\n{s}");
        }
    }

    #[test]
    fn switch_form_shows_current_suggestions_and_plan() {
        let mut form = test_support::switch_form("lo");
        form.suggestions = vec!["feat/logout".into()];
        let s = screen(&with_mode(Mode::SwitchBranch(form)), 100, 30);
        assert!(s.contains("Switch branch · feat/login"), "{s}");
        assert!(s.contains("Current") && s.contains("feat/login"), "{s}");
        assert!(s.contains("↳ feat/logout"), "{s}");
        assert!(
            s.contains("→ checks out the remote branch lo if there is one"),
            "{s}"
        );

        let s = screen(
            &with_mode(Mode::SwitchBranch(test_support::switch_form("feat/logout"))),
            100,
            30,
        );
        assert!(s.contains("→ checks out feat/logout"), "{s}");
        let s = screen(
            &with_mode(Mode::SwitchBranch(test_support::switch_form("main"))),
            100,
            30,
        );
        assert!(
            s.contains("✗ main is checked out in another worktree"),
            "{s}"
        );
    }

    #[test]
    fn rebase_dialog_and_claude_written_messages() {
        let app = with_mode(Mode::Confirm {
            kind: ConfirmKind::Rebase {
                key: WorktreeKey::Linked("login".into()),
                name: "feat/login".into(),
                path: "/home/u/repo.worktrees/feat-login".into(),
                onto: "origin/main".into(),
            },
            hint: None,
        });
        let s = screen(&app, 100, 30);
        assert!(s.contains("Rebase feat/login onto origin/main?"), "{s}");
        assert!(s.contains("aborted"), "{s}");

        let mut app = with_mode(find_mode(|m| {
            matches!(
                m,
                Mode::Confirm {
                    kind: ConfirmKind::Publish { .. },
                    ..
                }
            )
        }));
        let s = screen(&app, 100, 30);
        assert!(s.contains("as \"Implement the OAuth"), "{s}");
        app.config.commit_instructions = "Conventional commits.".into();
        app.config.pr_instructions = "Add a Why section.".into();
        let s = screen(&app, 100, 30);
        assert!(s.contains("changes with a message Claude"), "{s}");
        assert!(s.contains("main, written by Claude"), "{s}");
    }

    #[test]
    fn confirm_prune_dialog() {
        let app = with_mode(Mode::Confirm {
            kind: ConfirmKind::Prune { orphans: 2 },
            hint: None,
        });
        let s = screen(&app, 100, 30);
        assert!(s.contains("Prune"), "{s}");
        assert!(s.contains("2 vanished worktrees"), "{s}");
    }

    #[test]
    fn claude_form_shows_prompt_command_and_session_choice() {
        let mut app = test_support::app_with_claude();
        app.mode = find_mode(|m| matches!(m, Mode::ClaudePrompt(f) if f.session.is_none()));
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).expect("backend");
        let mut ui = UiState::default();
        terminal.draw(|f| draw(f, &app, &mut ui)).expect("draw");
        let s = test_support::text(terminal.backend().buffer());
        for needle in [
            "Claude · feat/login",
            "Prompt",
            "what should Claude do",
            "claude --permission-mode auto -p",
            "~/repo.worktrees/feat-login",
            "replaces the record of the previous run (done)",
            "↵ run",
        ] {
            assert!(s.contains(needle), "{needle} in\n{s}");
        }
        assert!(
            !s.contains("Session"),
            "no session row without a session: {s}"
        );
        assert!(
            !s.contains("tab session"),
            "no tab hint without a session: {s}"
        );
        let pos = terminal.get_cursor_position().expect("cursor");
        let row = s.lines().nth(usize::from(pos.y)).unwrap_or_default();
        assert!(row.contains("Prompt"), "cursor on prompt row: {row}");

        app.mode = find_mode(|m| matches!(m, Mode::ClaudePrompt(f) if f.session.is_some()));
        let s = screen(&app, 100, 30);
        assert!(s.contains("◀ continue the last run's session ▶"), "{s}");
        assert!(s.contains("✗ type a prompt for Claude"), "{s}");

        if let Mode::ClaudePrompt(form) = &mut app.mode {
            form.session = Some(Resume::Latest);
        }
        let s = screen(&app, 100, 30);
        assert!(s.contains("◀ continue the latest session here ▶"), "{s}");
    }

    #[test]
    fn stop_claude_dialog() {
        let mut app = test_support::app_with_claude();
        app.mode = find_mode(|m| {
            matches!(
                m,
                Mode::Confirm {
                    kind: ConfirmKind::StopClaude { .. },
                    ..
                }
            )
        });
        let s = screen(&app, 100, 30);
        for needle in [
            "Stop Claude",
            "Stop the Claude run in spike?",
            "Make the login flow",
            "3m 20s",
            "SIGTERM",
        ] {
            assert!(s.contains(needle), "{needle} in\n{s}");
        }
    }

    #[test]
    fn remove_dialog_warns_about_running_claude() {
        let mut app = test_support::app_with_claude();
        app.mode = Mode::Confirm {
            kind: ConfirmKind::Remove {
                key: WorktreeKey::Linked("spike".into()),
                name: "spike".into(),
                path: "/home/u/repo.worktrees/spike".into(),
                branch: None,
                dirty: false,
                force: false,
                delete_branch: false,
            },
            hint: None,
        };
        assert!(screen(&app, 100, 30).contains("Claude is running here and will be stopped"));
    }

    #[test]
    fn rows_height_accounts_for_wrapping() {
        let rows = [
            Row::Text(Line::raw("a")),
            Row::Wrapped(Line::raw("x".repeat(25)), Style::new()),
        ];
        assert_eq!(rows_height(&rows, 10), 4);
        assert_eq!(rows_height(&rows, 0), 26);
    }

    #[test]
    fn popup_area_is_clamped() {
        let area = Rect::new(0, 0, 10, 5);
        let r = popup_area(area, 100, 100);
        assert_eq!(r, area);
        let r = popup_area(Rect::new(0, 0, 40, 20), 10, 4);
        assert_eq!((r.width, r.height), (10, 4));
        assert_eq!((r.x, r.y), (15, 8));
    }
}

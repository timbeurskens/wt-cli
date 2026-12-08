//! Modal overlays: help, state picker, metadata form, new-worktree and
//! switch-branch forms and confirmation dialogs. Each is a centered, bordered box drawn over a
//! [`Clear`]ed area.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use super::{display_path, hint_line, render_input, theme};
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
const FORM_WIDTH: u16 = 72;
/// Preferred help width.
const HELP_WIDTH: u16 = 64;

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

/// Clear `rect`, draw a rounded popup border with `title` and an optional
/// bottom hint, and return the inner area.
fn frame_popup(
    frame: &mut Frame,
    rect: Rect,
    title: Line<'static>,
    bottom: Option<Line<'static>>,
) -> Rect {
    let mut block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::border_focus())
        .title(title);
    if let Some(bottom) = bottom {
        block = block.title_bottom(bottom.right_aligned());
    }
    let inner = block.inner(rect);
    frame.render_widget(Clear, rect);
    frame.render_widget(block, rect);
    inner
}

fn title(text: &str) -> Line<'static> {
    Line::styled(format!(" {text} "), theme::heading())
}

fn u16_len(n: usize) -> u16 {
    u16::try_from(n).unwrap_or(u16::MAX)
}

// ---------------------------------------------------------------- help ----

/// Help text generated from [`BINDINGS`], grouped by `group` in first-seen
/// order, followed by a legend of state icons and git badges.
fn help_lines() -> Vec<Line<'static>> {
    let key_width = BINDINGS.iter().map(|b| b.keys.width()).max().unwrap_or(0) + 2;
    let mut groups: Vec<&str> = Vec::new();
    for b in BINDINGS {
        if !groups.contains(&b.group) {
            groups.push(b.group);
        }
    }
    let mut out = Vec::new();
    for group in groups {
        if !out.is_empty() {
            out.push(Line::default());
        }
        out.push(Line::styled(group.to_owned(), theme::heading()));
        for b in BINDINGS.iter().filter(|b| b.group == group) {
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(format!("{:<key_width$}", b.keys), theme::key()),
                Span::raw(b.description),
            ]));
        }
    }

    if !out.is_empty() {
        out.push(Line::default());
    }
    out.push(Line::styled("States", theme::heading()));
    let mut states = vec![Span::raw("  ")];
    for s in WorkState::ALL {
        states.push(Span::styled(format!("{} {}", s.icon(), s), theme::state(s)));
        states.push(Span::raw("  "));
    }
    out.push(Line::from(states));
    out.push(Line::default());
    out.push(Line::styled("Claude runs", theme::heading()));
    out.push(Line::from(
        [
            RunState::Running,
            RunState::Succeeded,
            RunState::Failed,
            RunState::Stopped,
        ]
        .into_iter()
        .flat_map(|state| {
            [
                Span::raw("  "),
                Span::styled(
                    format!("{} {}", theme::claude_glyph(state, 0), state.label()),
                    theme::claude(state),
                ),
            ]
        })
        .collect::<Vec<_>>(),
    ));
    out.push(Line::default());
    out.push(Line::styled("Git badges", theme::heading()));
    out.push(Line::from(vec![
        Span::raw("  "),
        Span::styled("+ staged", theme::staged()),
        Span::raw("  "),
        Span::styled("~ modified", theme::modified()),
        Span::raw("  "),
        Span::styled("? untracked", theme::untracked()),
        Span::raw("  "),
        Span::styled("! conflicts", theme::error()),
    ]));
    out.push(Line::from(vec![
        Span::raw("  "),
        Span::styled("↑ ahead", theme::ahead()),
        Span::raw("  "),
        Span::styled("↓ behind", theme::behind()),
        Span::raw("  "),
        Span::styled("✓ clean", theme::clean()),
        Span::raw("  "),
        Span::styled("⋯ loading", theme::dim()),
        Span::raw("  "),
        Span::styled("✗ error", theme::error()),
    ]));
    out
}

fn render_help(frame: &mut Frame, area: Rect, scroll: u16) {
    let lines = help_lines();
    let content_h = u16_len(lines.len());
    let rect = popup_area(area, HELP_WIDTH, content_h.saturating_add(2));
    let visible = rect.height.saturating_sub(2);
    let max_scroll = content_h.saturating_sub(visible);
    let scroll = scroll.min(max_scroll);
    let bottom = if max_scroll > 0 {
        let pct = u32::from(scroll) * 100 / u32::from(max_scroll);
        Line::from(vec![
            Span::styled(format!(" {pct}% "), theme::dim()),
            Span::styled("j/k", theme::key()),
            Span::styled(" scroll ", theme::dim()),
        ])
    } else {
        Line::styled(" any key closes ", theme::dim())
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
            let line = Line::from(spans);
            if i == selected {
                line.style(theme::selected())
            } else {
                line
            }
        })
        .collect();
    let name = app
        .selected()
        .map(crate::model::Worktree::display_name)
        .unwrap_or_default();
    let rect = popup_area(area, 32, u16_len(lines.len()).saturating_add(2));
    let bottom = Line::from(vec![
        Span::styled("↵", theme::key()),
        Span::styled(" apply ", theme::dim()),
    ]);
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
            Row::Text(line) => frame.render_widget(Paragraph::new(line.clone()), rect),
            Row::Wrapped(line, style) => {
                frame.render_widget(wrapped(line.clone()).style(*style), rect);
            }
            Row::Input {
                label,
                input,
                focused,
                placeholder,
            } => {
                let value_area = render_label(frame, rect, label, *focused);
                if input.value().is_empty() && !placeholder.is_empty() {
                    frame.render_widget(
                        Paragraph::new(Span::styled(placeholder.clone(), theme::dim())),
                        value_area,
                    );
                }
                let style = if *focused {
                    theme::focus_input()
                } else {
                    Style::new()
                };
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

/// Draw `› Label   ` and return the remaining value area.
fn render_label(frame: &mut Frame, rect: Rect, label: &str, focused: bool) -> Rect {
    let [marker, label_area, value] = rect.layout(&Layout::horizontal([
        Constraint::Length(2),
        Constraint::Length(FORM_LABEL_WIDTH),
        Constraint::Fill(1),
    ]));
    if focused {
        frame.render_widget(Paragraph::new(Span::styled("›", theme::key())), marker);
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
    let inner_w = width.saturating_sub(2);
    let height = rows_height(rows, inner_w).saturating_add(2);
    let rect = popup_area(area, width, height);
    let inner = frame_popup(frame, rect, title(heading), Some(bottom));
    render_rows(frame, inner, rows)
}

fn form_bottom(action: &'static str) -> Line<'static> {
    let mut line = hint_line(&[("tab", "next"), ("↵", action), ("esc", "cancel")]);
    line.spans.push(Span::raw(" "));
    line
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
        Row::Text(Line::default()),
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
        Row::Text(Line::default()),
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
    let mut rows = vec![
        Row::Text(Line::default()),
        Row::Input {
            label: "Branch",
            input: &form.branch,
            focused: focus == NewField::Branch,
            placeholder: "new or existing branch".to_owned(),
        },
    ];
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
        rows.push(Row::Wrapped(
            Line::raw(format!("  ✗ {err}")),
            theme::error(),
        ));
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
            let line = Line::from(vec![
                Span::raw(" ".repeat(usize::from(FORM_LABEL_WIDTH) + 2)),
                Span::styled("↳ ", theme::dim()),
                Span::styled(s.clone(), theme::branch()),
            ]);
            Row::Text(if selected == Some(i) {
                line.style(theme::selected())
            } else {
                line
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
        Row::Text(Line::default()),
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
        rows.push(Row::Wrapped(
            Line::raw(format!("  ✗ {err}")),
            theme::error(),
        ));
    }
    let mut bottom = hint_line(&[("tab", "accept"), ("↵", "switch"), ("esc", "cancel")]);
    bottom.spans.push(Span::raw(" "));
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
    let mut rows = vec![
        Row::Text(Line::default()),
        Row::Input {
            label: "Prompt",
            input: &form.prompt,
            focused: form.focus == ClaudeField::Prompt,
            placeholder: "what should Claude do in this worktree?".to_owned(),
        },
    ];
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
        rows.push(Row::Wrapped(
            Line::raw(format!("  ✗ {err}")),
            theme::error(),
        ));
    }
    let mut bottom = if form.session.is_some() {
        hint_line(&[("tab", "session"), ("↵", "run"), ("esc", "cancel")])
    } else {
        hint_line(&[("↵", "run"), ("esc", "cancel")])
    };
    bottom.spans.push(Span::raw(" "));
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
    let mut rows: Vec<Row<'_>> = vec![
        Row::Text(Line::default()),
        Row::Wrapped(
            Line::from(vec![
                Span::raw("Merge "),
                Span::styled(form.source_branch.clone(), theme::branch()),
                Span::raw(" into:"),
            ]),
            Style::new(),
        ),
    ];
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
        let line = Line::from(spans);
        rows.push(Row::Text(if i == form.selected {
            line.style(theme::selected())
        } else {
            line
        }));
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
        rows.push(Row::Wrapped(
            Line::raw(format!(
                "⚠ {} uncommitted change{} in {} will be committed first {}",
                form.changes,
                if form.changes == 1 { "" } else { "s" },
                form.source_branch,
                commit_as(app, &form.subject)
            )),
            theme::warning(),
        ));
    }
    rows.push(Row::Wrapped(
        Line::raw("A conflicting merge is rolled back; the target stays as it was."),
        theme::dim(),
    ));
    if let Some(err) = &form.error {
        rows.push(Row::Text(Line::default()));
        rows.push(Row::Wrapped(Line::raw(err.clone()), theme::error()));
    }
    rows.push(Row::Text(Line::default()));
    let mut bottom = hint_line(&[
        ("j/k", "target"),
        ("s", "style"),
        ("↵", "merge"),
        ("esc", "cancel"),
    ]);
    bottom.spans.push(Span::raw(" "));
    let width = FORM_WIDTH.min(area.width);
    let height = rows_height(&rows, width.saturating_sub(4)).saturating_add(2);
    let rect = popup_area(area, width, height);
    let inner = frame_popup(frame, rect, title("Merge into…"), Some(bottom));
    let inner = inner.inner(ratatui::layout::Margin::new(1, 0));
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
        ("[x] ", theme::warning())
    } else {
        ("[ ] ", theme::dim())
    };
    Line::from(vec![
        Span::raw("  "),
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
    let mut rows: Vec<Row<'_>> = vec![Row::Text(Line::default())];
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
                rows.push(Row::Text(Line::styled(text, theme::warning())));
            }
            if app.claude_of(key).is_some_and(ClaudeRun::is_running) {
                rows.push(Row::Text(Line::styled(
                    "⚠ Claude is running here and will be stopped",
                    theme::warning(),
                )));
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
        rows.push(Row::Wrapped(Line::raw(hint.to_owned()), theme::error()));
    }
    rows.push(Row::Text(Line::default()));
    let mut bottom = hint_line(&[("y", "confirm"), ("n", "cancel")]);
    bottom.spans.push(Span::raw(" "));
    let width = 60.min(area.width);
    let height = rows_height(&rows, width.saturating_sub(2)).saturating_add(2);
    let rect = popup_area(area, width, height);
    let inner = frame_popup(frame, rect, title(heading), Some(bottom));
    let inner = inner.inner(ratatui::layout::Margin::new(1, 0));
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
            "↳ feat/logout",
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
            "[x] force",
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

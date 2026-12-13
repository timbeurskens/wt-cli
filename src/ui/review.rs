//! Full-screen review of one finished Claude run: what Claude was asked,
//! what it reported, and everything the worktree changed since its base.

use std::borrow::Cow;

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Padding, Paragraph};

use super::{WIDE_LAYOUT_MIN_WIDTH, detail, pad_to, pane_block, section, theme, truncate};
use crate::app::{App, RESULT_LINES, ReviewMouse, ReviewView};
use crate::claude;
use crate::model::{Load, WorktreeKey};
use crate::review::ReviewDiff;
use crate::semantic::{ChangeKind, EntityDiff, SemanticSummary, SummaryRow};

/// Render-derived state of the review view's panes, kept between frames.
#[derive(Debug, Default)]
pub struct ReviewPanes {
    /// Inner area of the summary pane in the last frame.
    pub summary: Rect,
    /// Inner area of the diff pane in the last frame.
    pub diff: Rect,
    /// First line the diff pane showed in the last frame, and the largest
    /// value that still fills it (the wheel scrolls between the two).
    pub diff_scroll: usize,
    pub diff_max: usize,
    /// First visible line of the summary pane.
    pub offset: usize,
    /// Line of the summary pane that holds the first change-summary row.
    pub first_row: usize,
    /// Number of change-summary rows.
    pub rows: usize,
    /// Selection the offset was last adjusted for.
    pub followed: Option<usize>,
    /// Review entry the offset belongs to.
    pub entry: Option<WorktreeKey>,
}

/// Lines one wheel notch scrolls.
const WHEEL_LINES: usize = 3;

impl ReviewPanes {
    /// Hit-test a mouse event against the last frame: a left click on a
    /// change-summary row selects it, the wheel scrolls the pane under the
    /// pointer (the summary pane right here, the diff pane through `App`).
    pub fn mouse(&mut self, event: MouseEvent) -> Option<ReviewMouse> {
        let at = Position::new(event.column, event.row);
        let in_summary = self.summary.contains(at);
        let in_diff = self.diff.contains(at);
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) if in_summary => {
                let line = self.offset + usize::from(event.row - self.summary.y);
                let row = line.checked_sub(self.first_row)?;
                (row < self.rows).then_some(ReviewMouse::Select(row))
            }
            MouseEventKind::ScrollDown if in_summary => {
                self.offset += WHEEL_LINES;
                None
            }
            MouseEventKind::ScrollUp if in_summary => {
                self.offset = self.offset.saturating_sub(WHEEL_LINES);
                None
            }
            MouseEventKind::ScrollDown if in_diff => Some(ReviewMouse::ScrollDiffTo(
                (self.diff_scroll + WHEEL_LINES).min(self.diff_max),
            )),
            MouseEventKind::ScrollUp if in_diff => Some(ReviewMouse::ScrollDiffTo(
                self.diff_scroll.saturating_sub(WHEEL_LINES),
            )),
            _ => None,
        }
    }
}

pub(super) fn render(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    view: &ReviewView,
    panes: &mut ReviewPanes,
) {
    // The panes overlap by one cell so they share the divider.
    let split = [Constraint::Percentage(40), Constraint::Fill(1)];
    let [summary, diff] = if area.width >= WIDE_LAYOUT_MIN_WIDTH {
        area.layout(&Layout::horizontal(split).spacing(-1))
    } else {
        area.layout(&Layout::vertical(split).spacing(-1))
    };
    render_summary(frame, summary, app, view, panes);
    render_diff(frame, diff, view, panes);
}

/// The run, the commits and the change summary, the selected row marked.
fn render_summary(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    view: &ReviewView,
    panes: &mut ReviewPanes,
) {
    let queue = app.review_queue();
    let position = queue
        .iter()
        .position(|k| k == &view.key)
        .map_or_else(String::new, |i| format!("{}/{} ", i + 1, queue.len()));
    let block = pane_block(Line::from(vec![
        Span::styled(" Review ", theme::pane_title(true)),
        Span::styled(position, theme::dim()),
        Span::styled(format!("{} ", view.name), theme::bold()),
    ]))
    .padding(Padding::horizontal(1));
    let inner = block.inner(area);
    let height = usize::from(inner.height);
    let width = usize::from(inner.width);
    let (mut lines, first_row) = summary_lines(app, view, width);
    if let Some(line) = view.selected.and_then(|i| lines.get_mut(first_row + i)) {
        let mut selected = std::mem::take(line);
        if let Some(gutter) = selected.spans.first_mut() {
            *gutter = Span::styled("▌ ", theme::selection_bar(true));
        }
        *line =
            pad_to(selected, width).patch_style(theme::row_selected().add_modifier(Modifier::BOLD));
    }

    if panes.entry.as_ref() != Some(&view.key) {
        panes.entry = Some(view.key.clone());
        panes.offset = 0;
        panes.followed = None;
    }
    if view.selected != panes.followed {
        if let Some(line) = view.selected.map(|i| first_row + i) {
            if line < panes.offset {
                panes.offset = line;
            } else if line >= panes.offset + height {
                panes.offset = line + 1 - height;
            }
        }
        panes.followed = view.selected;
    }
    panes.offset = panes.offset.min(lines.len().saturating_sub(height));
    panes.summary = inner;
    panes.first_row = first_row;
    panes.rows = view.diff.ready().map_or(0, |d| d.semantic.rows().len());

    let shown: Vec<Line> = lines.into_iter().skip(panes.offset).take(height).collect();
    frame.render_widget(Paragraph::new(shown).block(block), area);
}

/// The line diff, or the selected row's part of it with the lines inside a
/// selected entity marked in the gutter and the rest muted.
fn render_diff(frame: &mut Frame, area: Rect, view: &ReviewView, panes: &mut ReviewPanes) {
    let diff = view.diff.ready();
    let title = diff_title(diff, view.selected);
    let block = pane_block(Line::styled(
        format!(
            " {} ",
            truncate(&title, usize::from(area.width).saturating_sub(4))
        ),
        theme::pane_title(false),
    ));
    let inner = block.inner(area);
    panes.diff = inner;
    let visible = usize::from(inner.height);
    let width = usize::from(inner.width);
    let (mut scroll, mut max) = (0, 0);
    let shown: Vec<Line> = match (diff, &view.excerpt) {
        (Some(diff), Some(excerpt)) if excerpt.ranges.is_empty() => {
            let note = if diff.truncated {
                "beyond the truncated diff — o opens the worktree in your editor"
            } else {
                "no line diff for this entry"
            };
            vec![gutter(Line::styled(note, theme::dim()), false)]
        }
        (Some(diff), Some(excerpt)) => {
            max = excerpt.lines.saturating_sub(visible);
            scroll = view.scroll.min(max);
            let focused = !excerpt.focus.is_empty();
            excerpt
                .ranges
                .iter()
                .flat_map(|r| r.clone().zip(diff.patch.get(r.clone()).unwrap_or_default()))
                .skip(scroll)
                .take(visible)
                .map(|(i, l)| {
                    let inside = excerpt.in_focus(i);
                    pad_to(gutter(patch_line(l, focused && !inside), inside), width)
                })
                .collect()
        }
        (Some(diff), None) => {
            let trailer = diff.truncated.then(|| {
                Line::styled(
                    "… diff truncated — o opens the worktree in your editor",
                    theme::warning(),
                )
            });
            let total = diff.patch.len() + usize::from(trailer.is_some());
            max = total.saturating_sub(visible);
            scroll = view.scroll.min(max);
            diff.patch
                .get(scroll..)
                .unwrap_or_default()
                .iter()
                .map(|l| pad_to(gutter(patch_line(l, false), false), width))
                .chain(trailer.map(|l| gutter(l, false)))
                .take(visible)
                .collect()
        }
        (None, _) => Vec::new(),
    };
    panes.diff_scroll = scroll;
    panes.diff_max = max;
    frame.render_widget(Paragraph::new(shown).block(block), area);
}

/// `line` behind the diff pane's one-column gutter, which holds the bar
/// for lines inside the selected entity.
fn gutter(mut line: Line<'_>, inside: bool) -> Line<'_> {
    line.spans.insert(
        0,
        if inside {
            Span::styled("▌", theme::selection_bar(true))
        } else {
            Span::raw(" ")
        },
    );
    line
}

/// `line diff`, `src/a.rs` or `src/a.rs · function f`.
fn diff_title(diff: Option<&ReviewDiff>, selected: Option<usize>) -> String {
    let row = diff.zip(selected).and_then(|(d, i)| {
        let row = *d.semantic.rows().get(i)?;
        Some((d, row))
    });
    match row {
        Some((d, SummaryRow::File(i))) => d.semantic.files[i].path.clone(),
        Some((d, SummaryRow::Entity(i))) => {
            let e = &d.semantic.entities[i];
            format!("{} · {} {}", e.file, e.kind, e.name)
        }
        None => "line diff".to_owned(),
    }
}

/// A patch line, coloured by kind (see [`theme::diff_line`]), tabs expanded.
fn patch_line(line: &str, muted: bool) -> Line<'_> {
    let text = if line.contains('\t') {
        Cow::Owned(line.replace('\t', "    "))
    } else {
        Cow::Borrowed(line)
    };
    Line::styled(text, theme::diff_line(line, muted))
}

/// Start a `Title ───` section, after a blank line unless it is the first.
fn push_section(out: &mut Vec<Line<'static>>, title: &str, width: usize) {
    if !out.is_empty() {
        out.push(Line::default());
    }
    out.push(section(title, width));
}

/// The summary pane's lines: the Purpose section, the Claude section
/// (status, prompt, result; only with a run), the Changes section (counts and commits) and the Entities section (the
/// change summary as a tree); plus the index of the line that holds the
/// first change-summary row.
pub(super) fn summary_lines(
    app: &App,
    view: &ReviewView,
    width: usize,
) -> (Vec<Line<'static>>, usize) {
    let mut out = Vec::new();
    push_section(&mut out, "Purpose", width);
    let purpose = app.meta_of(&view.key).purpose.clone();
    out.push(if purpose.is_empty() {
        Line::styled("no purpose", theme::dim().add_modifier(Modifier::ITALIC))
    } else {
        Line::raw(truncate(&purpose, width).into_owned())
    });
    if let Some(run) = app.claude_of(&view.key) {
        push_section(&mut out, "Claude", width);
        out.push(Line::from(detail::claude_status_spans(app, run)));
        out.push(Line::from(vec![
            Span::styled("prompt  ", theme::label()),
            Span::raw(
                truncate(&claude::first_line(&run.prompt), width.saturating_sub(8)).into_owned(),
            ),
        ]));
        let result = run.result.as_deref().unwrap_or_default().trim();
        let result_lines: Vec<&str> = result.lines().collect();
        for line in result_lines.iter().take(RESULT_LINES) {
            out.push(Line::raw(format!(
                "  {}",
                truncate(line, width.saturating_sub(2))
            )));
        }
        if result_lines.len() > RESULT_LINES {
            out.push(Line::styled(
                format!(
                    "  … {} more lines (C opens the session)",
                    result_lines.len() - RESULT_LINES
                ),
                theme::dim(),
            ));
        }
    }
    push_section(&mut out, "Changes", width);
    let mut first_row = out.len();
    match &view.diff {
        Load::Pending => out.push(Line::from(vec![
            Span::styled(theme::spinner(app.tick), theme::key()),
            Span::styled(" loading the diff…", theme::dim()),
        ])),
        Load::Failed(e) => out.push(Line::styled(format!("✗ {e}"), theme::error())),
        Load::Ready(diff) => {
            let has_run = app.claude_of(&view.key).is_some();
            out.extend(diff_header(app, diff, has_run, width));
            let summary = &diff.semantic;
            if !summary.is_empty() || summary.unavailable.is_some() {
                push_section(&mut out, "Entities", width);
            }
            // The counts line comes first.
            first_row = out.len() + 1;
            out.extend(entity_lines(summary, width));
        }
    }
    (out, first_row)
}

fn diff_header(app: &App, diff: &ReviewDiff, has_run: bool, width: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    if diff.is_empty() {
        let dismiss = if has_run {
            " — x dismisses this run"
        } else {
            ""
        };
        out.push(Line::styled(
            format!("No changes against {}{dismiss}", diff.base),
            theme::dim(),
        ));
        return out;
    }
    let mut summary = vec![
        Span::styled("vs ", theme::label()),
        Span::styled(diff.base.clone(), theme::branch()),
        Span::styled(" · ", theme::dim()),
        Span::raw(format!(
            "{} file{}",
            diff.files,
            if diff.files == 1 { "" } else { "s" }
        )),
        Span::raw(" "),
        Span::styled(format!("+{}", diff.added), theme::clean()),
        Span::raw(" "),
        Span::styled(format!("−{}", diff.removed), theme::error()),
    ];
    if !diff.commits.is_empty() {
        summary.push(Span::styled(" · ", theme::dim()));
        summary.push(Span::raw(format!(
            "{} commit{}",
            diff.commits.len(),
            if diff.commits.len() == 1 { "" } else { "s" }
        )));
    }
    if !diff.untracked.is_empty() {
        summary.push(Span::styled(" · ", theme::dim()));
        summary.push(Span::styled(
            format!("{} untracked", diff.untracked.len()),
            theme::untracked(),
        ));
    }
    out.push(Line::from(summary));
    for commit in &diff.commits {
        let mut line = detail::commit_line(app.now, commit, width.saturating_sub(2));
        line.spans.insert(0, Span::raw("  "));
        out.push(line);
    }
    out
}

/// The change summary: a counts line, then one line per row of
/// [`SemanticSummary::rows`] (files with their entities as a tree, each
/// behind a two-column gutter for the selection bar), then the note when it
/// is unavailable.
fn entity_lines(summary: &SemanticSummary, width: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    if !summary.is_empty() {
        let counts = summary.counts();
        let mut line = Vec::new();
        for (n, glyph, style) in [
            (counts.added, "+", theme::clean()),
            (counts.modified, "~", theme::modified()),
            (counts.deleted, "−", theme::error()),
            (counts.moved, "→", theme::branch()),
        ] {
            if n > 0 {
                if !line.is_empty() {
                    line.push(Span::raw(" "));
                }
                line.push(Span::styled(format!("{glyph}{n}"), style));
            }
        }
        if counts.cosmetic > 0 {
            line.push(Span::styled(
                format!(" · {} cosmetic", counts.cosmetic),
                theme::dim(),
            ));
        }
        out.push(Line::from(line));
        for group in summary.by_file() {
            let file = group.file;
            let mut line = vec![
                Span::raw("  "),
                Span::styled(file.path.clone(), theme::bold()),
            ];
            if file.regions > 0 {
                line.push(Span::styled(
                    format!(
                        "  ~{} region{}",
                        file.regions,
                        if file.regions == 1 { "" } else { "s" }
                    ),
                    theme::modified(),
                ));
            }
            if let Some(label) = file.label() {
                line.push(Span::styled(format!("  {label}"), theme::dim()));
            }
            out.push(Line::from(line));
            let last = group.entities.len().saturating_sub(1);
            out.extend(
                group
                    .entities
                    .iter()
                    .enumerate()
                    .map(|(i, e)| entity_line(e, i == last)),
            );
        }
    }
    if let Some(unavailable) = &summary.unavailable {
        out.push(Line::styled(
            truncate(&format!("  {unavailable}"), width).into_owned(),
            theme::dim(),
        ));
    }
    out
}

/// `  ├─ ~ function name  L1–7`; `last` closes the branch with `└─`.
fn entity_line(entity: &EntityDiff, last: bool) -> Line<'static> {
    let glyph_style = if entity.cosmetic {
        theme::dim()
    } else {
        match entity.change {
            ChangeKind::Added => theme::clean(),
            ChangeKind::Modified => theme::modified(),
            ChangeKind::Deleted => theme::error(),
            ChangeKind::Moved | ChangeKind::Renamed | ChangeKind::Reordered => theme::branch(),
        }
    };
    let name_style = if entity.cosmetic {
        theme::dim()
    } else {
        Style::default()
    };
    let mut spans = vec![
        Span::raw("  "),
        Span::styled(if last { "└─ " } else { "├─ " }, theme::border()),
        Span::styled(format!("{} ", entity.glyph()), glyph_style),
        Span::styled(format!("{} ", entity.kind), theme::dim()),
        Span::styled(entity.name.clone(), name_style),
    ];
    if let Some(from) = &entity.from {
        spans.push(Span::styled(format!(" from {from}"), theme::dim()));
    }
    if let Some(lines) = entity.lines_label() {
        spans.push(Span::styled(format!("  {lines}"), theme::dim()));
    }
    if entity.cosmetic {
        spans.push(Span::styled("  cosmetic", theme::dim()));
    }
    Line::from(spans)
}

//! Full-screen review of one finished Claude run: what Claude was asked,
//! what it reported, and everything the worktree changed since its base.

use std::borrow::Cow;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph};

use super::{detail, hint_line, theme, truncate};
use crate::app::{App, RESULT_LINES, ReviewView};
use crate::claude;
use crate::model::Load;
use crate::review::ReviewDiff;
use crate::semantic::{ChangeKind, EntityDiff, SemanticSummary};

pub(super) fn render(frame: &mut Frame, area: Rect, app: &App, view: &ReviewView) {
    let queue = app.review_queue();
    let position = queue
        .iter()
        .position(|k| k == &view.key)
        .map_or_else(String::new, |i| format!("{}/{} ", i + 1, queue.len()));
    let accept = if app.has_remote {
        "publish PR"
    } else {
        "merge"
    };
    let mut bottom = hint_line(&[
        ("a", accept),
        ("m", "merge into…"),
        ("c", "follow up"),
        ("x", "dismiss"),
        ("d", "discard"),
        ("n/p", "next/prev"),
    ]);
    bottom.spans.push(Span::raw(" "));
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::border_focus())
        .title(Line::from(vec![
            Span::styled(" Review ", theme::heading()),
            Span::styled(position, theme::dim()),
            Span::styled(format!("{} ", view.name), theme::bold()),
        ]))
        .title_bottom(bottom.right_aligned());
    let inner = block.inner(area);
    let width = usize::from(inner.width);
    let visible = usize::from(inner.height);

    // Only the visible window of the (possibly huge) patch is turned into
    // lines: everything above it is small and built in full.
    let header = lines(app, view, width);
    let (patch, trailer): (&[String], _) = match &view.diff {
        Load::Ready(diff) if !diff.is_empty() => (
            &diff.patch,
            diff.truncated.then(|| {
                Line::styled(
                    "… diff truncated — o opens the worktree in your editor",
                    theme::warning(),
                )
            }),
        ),
        _ => (&[], None),
    };
    let total = header.len() + patch.len() + usize::from(trailer.is_some());
    let scroll = view.scroll.min(total.saturating_sub(visible));
    let skip_patch = scroll.saturating_sub(header.len());
    let shown: Vec<Line> = header
        .into_iter()
        .skip(scroll)
        .chain(
            patch
                .get(skip_patch..)
                .unwrap_or_default()
                .iter()
                .map(|l| patch_line(l)),
        )
        .chain(trailer.filter(|_| skip_patch <= patch.len()))
        .take(visible)
        .collect();
    frame.render_widget(Paragraph::new(shown).block(block), area);
}

/// A patch line, coloured by kind, tabs expanded.
fn patch_line(line: &str) -> Line<'_> {
    let text = if line.contains('\t') {
        Cow::Owned(line.replace('\t', "    "))
    } else {
        Cow::Borrowed(line)
    };
    Line::styled(text, theme::diff_line(line))
}

/// Everything above the patch: the run's prompt and result, the diff
/// summary, commits and untracked files.
pub(super) fn lines(app: &App, view: &ReviewView, width: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    if let Some(run) = app.claude_of(&view.key) {
        out.push(detail::claude_status_line(app, run));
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
        out.push(Line::default());
    }
    match &view.diff {
        Load::Pending => out.push(Line::from(vec![
            Span::styled(theme::spinner(app.tick), theme::key()),
            Span::styled(" loading the diff…", theme::dim()),
        ])),
        Load::Failed(e) => out.push(Line::styled(format!("✗ {e}"), theme::error())),
        Load::Ready(diff) => out.extend(diff_header(app, diff, width)),
    }
    out
}

fn diff_header(app: &App, diff: &ReviewDiff, width: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    if diff.is_empty() {
        out.push(Line::styled(
            format!("No changes against {} — x dismisses this run", diff.base),
            theme::dim(),
        ));
        return out;
    }
    let mut summary = vec![
        Span::styled("changes ", theme::label()),
        Span::styled(format!("vs {}", diff.base), theme::branch()),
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
    for file in &diff.untracked {
        out.push(Line::from(vec![
            Span::styled("  ?? ", theme::untracked()),
            Span::raw(file.clone()),
        ]));
    }
    out.extend(entity_lines(&diff.semantic, width));
    out.push(Line::default());
    out
}

/// The changed functions, types and sections, file by file. Line count:
/// see `App::review_header_len`.
fn entity_lines(summary: &SemanticSummary, width: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    if !summary.is_empty() {
        let counts = summary.counts();
        let mut line = vec![Span::styled("entities ", theme::label())];
        for (n, glyph, style) in [
            (counts.added, "+", theme::clean()),
            (counts.modified, "~", theme::modified()),
            (counts.deleted, "−", theme::error()),
            (counts.moved, "→", theme::branch()),
        ] {
            if n > 0 {
                line.push(Span::styled(format!(" {glyph}{n}"), style));
            }
        }
        if counts.cosmetic > 0 {
            line.push(Span::styled(
                format!(" · {} format-only", counts.cosmetic),
                theme::dim(),
            ));
        }
        out.push(Line::from(line));
        for group in summary.by_file() {
            let mut file = vec![Span::styled(format!("  {}", group.file), theme::bold())];
            if group.regions > 0 {
                file.push(Span::styled(
                    format!(
                        "  ~{} region{}",
                        group.regions,
                        if group.regions == 1 { "" } else { "s" }
                    ),
                    theme::modified(),
                ));
            }
            out.push(Line::from(file));
            out.extend(group.entities.iter().map(entity_line));
        }
    }
    if !summary.skipped.is_empty() {
        let n = summary.skipped.len();
        let text = format!(
            "  {n} file{} not analysed: {}",
            if n == 1 { "" } else { "s" },
            summary.skipped.join(", ")
        );
        out.push(Line::styled(
            truncate(&text, width).into_owned(),
            theme::dim(),
        ));
    }
    out
}

fn entity_line(entity: &EntityDiff) -> Line<'static> {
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
        Span::styled(format!("    {} ", entity.glyph()), glyph_style),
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
        spans.push(Span::styled("  format only", theme::dim()));
    }
    Line::from(spans)
}

//! Detail pane for the selected worktree.

use ratatui::Frame;
use ratatui::layout::{Constraint, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use super::{display_path, theme, truncate, truncate_start};
use crate::app::App;
use crate::git::{FileChange, StatusSummary};
use crate::meta::WorktreeMeta;
use crate::model::{GitSnapshot, Load, Worktree};
use crate::timefmt;

/// Width of the label column (`upstream  `).
const LABEL_WIDTH: usize = 10;
/// At most this many changed files are listed.
const MAX_CHANGES: usize = 10;
/// Short sha length used for detached HEADs.
const SHORT_SHA: usize = 7;

/// Render the detail pane into `area`.
pub(super) fn render(frame: &mut Frame, area: Rect, app: &App) {
    let Some(wt) = app.selected() else {
        let block = block(Line::styled(" Details ", theme::heading()));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let msg = Paragraph::new(Line::styled("No worktree selected", theme::dim())).centered();
        frame.render_widget(msg, inner.centered_vertically(Constraint::Length(1)));
        return;
    };
    let meta = app.meta_of(&wt.info.key);
    let block = block(title(wt, &meta));
    let width = usize::from(block.inner(area).width);
    let lines = lines(app, wt, &meta, width);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn block(title: Line<'static>) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::border())
        .title(title)
}

/// ` name  ● review ` block title.
fn title(wt: &Worktree, meta: &WorktreeMeta) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!(" {} ", wt.display_name()), theme::heading()),
        Span::styled(
            format!(" {} {} ", meta.state.icon(), meta.state),
            theme::state(meta.state),
        ),
    ])
}

/// All content lines of the pane; `width` is the inner width used to
/// truncate single-line entries (files, commits) instead of wrapping them.
fn lines(app: &App, wt: &Worktree, meta: &WorktreeMeta, width: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    out.extend(markers(wt, meta));
    out.extend(facts(app, wt, meta, width));
    out.extend(about(meta));
    out.extend(snapshot_sections(app, wt, width));
    out
}

/// `★ pinned  🔒 locked (reason)  main worktree` line, if any apply.
fn markers(wt: &Worktree, meta: &WorktreeMeta) -> Option<Line<'static>> {
    let mut spans = Vec::new();
    let mut push = |text: String, style| {
        if !spans.is_empty() {
            spans.push(Span::raw("  "));
        }
        spans.push(Span::styled(text, style));
    };
    if meta.pinned {
        push("★ pinned".to_owned(), theme::pin());
    }
    if wt.info.is_main {
        push("⌂ main worktree".to_owned(), theme::dim());
    }
    if let Some(reason) = &wt.info.locked {
        let text = if reason.is_empty() {
            "🔒 locked".to_owned()
        } else {
            format!("🔒 locked ({reason})")
        };
        push(text, theme::warning());
    }
    if let Some(reason) = &wt.info.prunable {
        let text = if reason.is_empty() {
            "prunable".to_owned()
        } else {
            format!("prunable: {reason}")
        };
        push(text, theme::error());
    }
    (!spans.is_empty()).then(|| Line::from(spans))
}

/// `label     value…` line.
fn field(label: &str, value: Vec<Span<'static>>) -> Line<'static> {
    let mut spans = vec![Span::styled(
        format!("{label:<LABEL_WIDTH$}"),
        theme::label(),
    )];
    spans.extend(value);
    Line::from(spans)
}

/// Path, branch/HEAD, upstream, status and dates.
fn facts(app: &App, wt: &Worktree, meta: &WorktreeMeta, width: usize) -> Vec<Line<'static>> {
    let path = display_path(&wt.info.path, app.path_ctx.home.as_deref());
    let path = truncate_start(&path, width.saturating_sub(LABEL_WIDTH)).into_owned();
    let mut out = vec![field("path", vec![Span::raw(path)])];
    out.push(field("branch", branch_spans(wt)));

    if let Some(status) = wt.snapshot.ready().map(|s| &s.status) {
        out.push(field("upstream", upstream_spans(status)));
    }
    out.push(field("status", status_spans(&wt.snapshot)));

    let mut dates = Vec::new();
    if let Some(ts) = meta.created_at {
        dates.push(Span::styled("created ", theme::dim()));
        dates.push(Span::raw(timefmt::date(ts)));
    }
    if let Some(ts) = meta.updated_at {
        if !dates.is_empty() {
            dates.push(Span::styled(" · ", theme::dim()));
        }
        dates.push(Span::styled("updated ", theme::dim()));
        dates.push(Span::raw(timefmt::date(ts)));
    }
    if !dates.is_empty() {
        out.push(field("meta", dates));
    }
    out
}

fn branch_spans(wt: &Worktree) -> Vec<Span<'static>> {
    if wt.info.is_bare {
        return vec![Span::styled("bare repository", theme::dim())];
    }
    if let Some(branch) = &wt.info.branch {
        return vec![Span::styled(branch.clone(), theme::branch())];
    }
    match &wt.info.head {
        Some(sha) => {
            let short: String = sha.chars().take(SHORT_SHA).collect();
            vec![
                Span::styled("detached @ ", theme::warning()),
                Span::styled(short, theme::sha()),
            ]
        }
        None => vec![Span::styled("no commits yet", theme::dim())],
    }
}

fn upstream_spans(status: &StatusSummary) -> Vec<Span<'static>> {
    let Some(upstream) = &status.upstream else {
        return vec![Span::styled("none", theme::dim())];
    };
    let mut spans = vec![Span::raw(upstream.clone())];
    match (status.ahead.unwrap_or(0), status.behind.unwrap_or(0)) {
        (0, 0) => spans.push(Span::styled("  up to date", theme::clean())),
        (ahead, behind) => {
            if ahead > 0 {
                spans.push(Span::styled(format!("  ↑{ahead} ahead"), theme::ahead()));
            }
            if behind > 0 {
                spans.push(Span::styled(format!("  ↓{behind} behind"), theme::behind()));
            }
        }
    }
    spans
}

fn status_spans(snapshot: &Load<GitSnapshot>) -> Vec<Span<'static>> {
    match snapshot {
        Load::Pending => vec![Span::styled("loading…", theme::dim())],
        Load::Failed(err) => vec![Span::styled(format!("✗ {err}"), theme::error())],
        Load::Ready(snap) if snap.status.is_clean() => {
            vec![Span::styled("✓ clean", theme::clean())]
        }
        Load::Ready(snap) => {
            let st = &snap.status;
            let mut spans: Vec<Span<'static>> = Vec::new();
            for (n, label, style) in [
                (st.staged, "staged", theme::staged()),
                (st.modified, "modified", theme::modified()),
                (st.untracked, "untracked", theme::untracked()),
                (st.conflicted, "conflicted", theme::error()),
            ] {
                if n == 0 {
                    continue;
                }
                if !spans.is_empty() {
                    spans.push(Span::styled(" · ", theme::dim()));
                }
                spans.push(Span::styled(format!("{n} {label}"), style));
            }
            spans
        }
    }
}

/// Purpose, tags, link and notes.
fn about(meta: &WorktreeMeta) -> Vec<Line<'static>> {
    let mut out = vec![Line::default()];
    out.push(Line::styled("Purpose", theme::heading()));
    if meta.purpose.is_empty() {
        out.push(hint("press e to describe this worktree"));
    } else {
        out.push(Line::raw(meta.purpose.clone()));
    }
    if !meta.tags.is_empty() {
        let mut spans = Vec::new();
        for tag in &meta.tags {
            if !spans.is_empty() {
                spans.push(Span::raw(" "));
            }
            spans.push(Span::styled(format!("#{tag}"), theme::tag()));
        }
        out.push(field("tags", spans));
    }
    if let Some(link) = meta.link.as_ref().filter(|l| !l.is_empty()) {
        out.push(field(
            "link",
            vec![Span::styled(link.clone(), theme::link())],
        ));
    }

    out.push(Line::default());
    out.push(Line::styled("Notes", theme::heading()));
    if meta.notes.trim().is_empty() {
        out.push(hint("press N to add notes"));
    } else {
        out.extend(meta.notes.lines().map(|l| Line::raw(l.to_owned())));
    }
    out
}

fn hint(text: &'static str) -> Line<'static> {
    Line::styled(text, theme::dim())
}

/// Changed files and recent commits (or why they are unavailable).
fn snapshot_sections(app: &App, wt: &Worktree, width: usize) -> Vec<Line<'static>> {
    if wt.info.is_bare {
        return Vec::new();
    }
    let snap = match &wt.snapshot {
        Load::Ready(s) => s,
        Load::Pending if wt.info.prunable.is_none() => {
            return vec![Line::default(), hint("loading git status…")];
        }
        Load::Pending | Load::Failed(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    if !snap.status.files.is_empty() {
        out.push(Line::default());
        out.push(Line::from(vec![
            Span::styled("Changes ", theme::heading()),
            Span::styled(format!("({})", snap.status.change_count()), theme::dim()),
        ]));
        out.extend(
            snap.status
                .files
                .iter()
                .take(MAX_CHANGES)
                .map(|f| change_line(f, width)),
        );
        let more = snap.status.files.len().saturating_sub(MAX_CHANGES);
        if more > 0 {
            out.push(Line::styled(format!("   +{more} more"), theme::dim()));
        }
    }

    out.push(Line::default());
    out.push(Line::styled("Recent commits", theme::heading()));
    if snap.commits.is_empty() {
        out.push(hint("no commits yet"));
    }
    let limit = app.config.recent_commits;
    for commit in snap.commits.iter().take(limit) {
        let age = timefmt::relative(app.now, commit.timestamp);
        let prefix = format!("{} {age:>4}  ", commit.sha);
        let subject = truncate(&commit.subject, width.saturating_sub(prefix.width())).into_owned();
        out.push(Line::from(vec![
            Span::styled(commit.sha.clone(), theme::sha()),
            Span::styled(format!(" {age:>4}  "), theme::dim()),
            Span::raw(subject),
        ]));
    }
    out
}

/// ` XY path` with coloured status letters; renames show `old → new`.
fn change_line(f: &FileChange, width: usize) -> Line<'static> {
    let (x, y) = if f.is_untracked() {
        ('?', '?')
    } else {
        (f.index, f.worktree)
    };
    let shown = |c: char| if c == '.' { ' ' } else { c };
    let path = match &f.orig_path {
        Some(orig) => format!("{orig} → {}", f.path),
        None => f.path.clone(),
    };
    let path = truncate_start(&path, width.saturating_sub(4)).into_owned();
    let path_style = if f.is_conflicted() {
        theme::error()
    } else {
        ratatui::style::Style::new()
    };
    Line::from(vec![
        Span::raw(" "),
        Span::styled(shown(x).to_string(), theme::status_letter(x, true)),
        Span::styled(shown(y).to_string(), theme::status_letter(y, false)),
        Span::raw(" "),
        Span::styled(path, path_style),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::WorkState;
    use crate::ui::test_support::{self, screen};

    fn text(lines: &[Line<'_>]) -> String {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn shows_full_details_of_selected() {
        let app = test_support::app();
        let s = screen(&app, 140, 50);
        for needle in [
            "feat/login",
            "◎ review",
            "~/repo.worktrees/feat-login",
            "origin/feat/login",
            "↑3 ahead",
            "↓1 behind",
            "1 staged",
            "2 modified",
            "Implement the OAuth login flow",
            "#auth #frontend",
            "https://example.com/pr/42",
            "Waiting on API review.",
            "Second line of notes.",
            "Changes (4)",
            "src/old.rs → src/new.rs",
            "abc1234",
            "Add login form",
            "★ pinned",
        ] {
            assert!(s.contains(needle), "missing {needle:?} in\n{s}");
        }
    }

    #[test]
    fn pending_failed_detached_and_prunable() {
        let app = test_support::app();
        let spike = text(&lines(
            &app,
            &app.worktrees[2],
            &app.meta_of(&app.worktrees[2].info.key),
            60,
        ));
        assert!(spike.contains("detached @ 0123456"), "{spike}");
        assert!(spike.contains("loading…"), "{spike}");
        assert!(spike.contains("locked (on usb drive)"), "{spike}");
        assert!(spike.contains("press N to add notes"), "{spike}");

        let gone = text(&lines(
            &app,
            &app.worktrees[3],
            &WorktreeMeta::default(),
            60,
        ));
        assert!(gone.contains("✗ no such directory"), "{gone}");
        assert!(gone.contains("prunable"), "{gone}");
        assert!(gone.contains("press e to describe"), "{gone}");
    }

    #[test]
    fn bare_entry() {
        let mut app = test_support::app();
        app.worktrees[0].info.is_bare = true;
        app.worktrees[0].info.branch = None;
        app.worktrees[0].info.head = None;
        app.worktrees[0].snapshot = Load::Pending;
        let out = text(&lines(
            &app,
            &app.worktrees[0],
            &WorktreeMeta::default(),
            60,
        ));
        assert!(out.contains("bare repository"), "{out}");
        assert!(!out.contains("Recent commits"), "{out}");
    }

    #[test]
    fn many_changes_are_capped() {
        let mut app = test_support::app();
        if let Load::Ready(snap) = &mut app.worktrees[1].snapshot {
            snap.status.files = (0..15)
                .map(|i| FileChange {
                    path: format!("f{i}"),
                    orig_path: None,
                    index: 'M',
                    worktree: '.',
                })
                .collect();
        }
        let out = text(&lines(
            &app,
            &app.worktrees[1],
            &WorktreeMeta::default(),
            60,
        ));
        assert!(out.contains("+5 more"), "{out}");
        assert!(out.contains("f9") && !out.contains("f10"), "{out}");
    }

    #[test]
    fn clean_snapshot_and_upstream_states() {
        let app = test_support::app();
        let out = text(&lines(
            &app,
            &app.worktrees[0],
            &WorktreeMeta::default(),
            60,
        ));
        assert!(out.contains("✓ clean"), "{out}");
        assert!(out.contains("upstream  none"), "{out}");
        let st = StatusSummary {
            upstream: Some("origin/x".into()),
            ahead: Some(0),
            behind: Some(0),
            ..StatusSummary::default()
        };
        let joined: String = upstream_spans(&st)
            .iter()
            .map(|s| s.content.to_string())
            .collect();
        assert_eq!(joined, "origin/x  up to date");
    }

    #[test]
    fn title_has_state_badge() {
        let app = test_support::app();
        let meta = WorktreeMeta {
            state: WorkState::Paused,
            ..WorktreeMeta::default()
        };
        let t = title(&app.worktrees[0], &meta);
        let joined: String = t.spans.iter().map(|s| s.content.to_string()).collect();
        assert!(
            joined.contains("main") && joined.contains("‖ paused"),
            "{joined}"
        );
    }

    #[test]
    fn no_selection_placeholder() {
        let mut app = test_support::app();
        app.view.clear();
        assert!(screen(&app, 120, 30).contains("No worktree selected"));
    }
}

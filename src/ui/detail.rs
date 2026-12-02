//! Detail pane for the selected worktree.

use ratatui::Frame;
use ratatui::layout::{Constraint, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use super::{display_path, theme, truncate, truncate_start};
use crate::app::{App, ClaudeStatus};
use crate::claude::{self, ClaudeRun, RunState};
use crate::git::{CommitInfo, FileChange, StatusSummary};
use crate::github::{self, Checks, Review};
use crate::meta::WorktreeMeta;
use crate::model::{GitSnapshot, Load, Worktree};
use crate::timefmt;

/// Width of the label column (`upstream  `).
const LABEL_WIDTH: usize = 10;
/// At most this many changed files are listed.
const MAX_CHANGES: usize = 10;
/// Short sha length used for detached HEADs.
const SHORT_SHA: usize = 7;
/// At most this many lines of a Claude result are shown.
const MAX_RESULT_LINES: usize = 8;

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
    out.extend(claude_section(app, wt, width));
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
    out.extend(pr_lines(app, wt, meta, width));
    if let Some(merged) = &meta.merged {
        let mut spans = vec![
            Span::raw("into "),
            Span::styled(merged.into.clone(), theme::branch()),
            Span::styled(format!(" · {}", timefmt::date(merged.at)), theme::dim()),
        ];
        if wt.info.head.as_deref() != Some(merged.head.as_str()) {
            spans.push(Span::styled("  (new commits since)", theme::warning()));
        }
        out.push(field("merged", spans));
    }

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

/// `pr        #12 open · approved · ✓ checks passed` plus its title and the
/// suggested state, if any.
fn pr_lines(app: &App, wt: &Worktree, meta: &WorktreeMeta, width: usize) -> Vec<Line<'static>> {
    let Some(pr) = app.pr_of(wt) else {
        return match (&app.github.error, wt.info.branch.is_some()) {
            (Some(e), true) if !app.github.loaded => vec![field(
                "pr",
                vec![Span::styled(
                    truncate(
                        &format!("couldn't load: {e}"),
                        width.saturating_sub(LABEL_WIDTH),
                    )
                    .into_owned(),
                    theme::dim(),
                )],
            )],
            _ => Vec::new(),
        };
    };
    let mut spans = vec![
        Span::styled(
            format!("#{} ", pr.number),
            theme::pr(pr.state).add_modifier(ratatui::style::Modifier::BOLD),
        ),
        Span::styled(pr.state.label(), theme::pr(pr.state)),
    ];
    if let Some(review) = pr.review.filter(|_| pr.state.is_open()) {
        spans.push(Span::styled(" · ", theme::dim()));
        let style = match review {
            Review::Approved => theme::clean(),
            Review::ChangesRequested => theme::error(),
            Review::ReviewRequired => theme::warning(),
        };
        spans.push(Span::styled(review.label(), style));
    }
    if pr.checks != Checks::None && pr.state.is_open() {
        spans.push(Span::styled(" · ", theme::dim()));
        spans.push(Span::styled(
            format!("{} {}", theme::checks_glyph(pr.checks), pr.checks.label()),
            theme::checks(pr.checks),
        ));
    }
    let mut out = vec![field("pr", spans)];
    out.push(field(
        "",
        vec![Span::raw(
            truncate(&pr.title, width.saturating_sub(LABEL_WIDTH)).into_owned(),
        )],
    ));
    if let Some(state) = github::suggested_state(pr, meta.state) {
        out.push(field(
            "",
            vec![
                Span::styled("a ", theme::key()),
                Span::styled("sets ", theme::dim()),
                Span::styled(format!("{} {state}", state.icon()), theme::state(state)),
                Span::styled(
                    format!(" ({})", github::suggestion_reason(pr)),
                    theme::dim(),
                ),
            ],
        ));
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

/// The worktree's Claude run: status line, prompt, then the current
/// activity (running) or the result (finished). Empty without a run.
fn claude_section(app: &App, wt: &Worktree, width: usize) -> Vec<Line<'static>> {
    let run = match app.claude_status(&wt.info.key) {
        None => return Vec::new(),
        Some(ClaudeStatus::Starting) => {
            return vec![
                Line::default(),
                Line::from(vec![
                    Span::styled("Claude  ", theme::heading()),
                    Span::styled(
                        format!("{} starting…", theme::spinner(app.tick)),
                        theme::claude(RunState::Running),
                    ),
                ]),
            ];
        }
        Some(ClaudeStatus::Run(run)) => run,
    };
    let value_width = width.saturating_sub(LABEL_WIDTH);
    let mut out = vec![Line::default(), claude_status_line(app, run)];
    out.push(field(
        "prompt",
        vec![Span::raw(
            truncate(&claude::first_line(&run.prompt), value_width).into_owned(),
        )],
    ));

    if run.is_running() {
        let activity = match &run.activity {
            Some(a) => Span::raw(truncate(a, value_width).into_owned()),
            None => Span::styled("thinking…", theme::dim()),
        };
        out.push(field("now", vec![activity]));
        out.push(hint("x stops the run"));
        return out;
    }

    let style = match run.state {
        RunState::Failed | RunState::Interrupted => theme::error(),
        _ => ratatui::style::Style::new(),
    };
    let result = run.result.as_deref().unwrap_or(match run.state {
        RunState::Interrupted => "the process ended without reporting a result",
        RunState::Stopped => "stopped before finishing",
        _ => "",
    });
    let lines: Vec<&str> = result.trim().lines().collect();
    for line in lines.iter().take(MAX_RESULT_LINES) {
        out.push(Line::styled(format!("  {line}"), style));
    }
    let more = lines.len().saturating_sub(MAX_RESULT_LINES);
    if more > 0 {
        out.push(Line::styled(format!("  … {more} more lines"), theme::dim()));
    }
    if run.permission_denials > 0 {
        let n = run.permission_denials;
        let noun = if n == 1 {
            "tool call was"
        } else {
            "tool calls were"
        };
        out.push(Line::styled(
            format!("⚠ {n} {noun} denied — see claude_command in the config"),
            theme::warning(),
        ));
    }
    let resume = if run.session_id.is_some() {
        "C continues the session · "
    } else {
        ""
    };
    out.push(Line::styled(
        format!("{resume}c new prompt · x dismiss"),
        theme::dim(),
    ));
    out
}

/// `Claude  ✻ done · 4m 12s · 12 turns · $0.43`.
pub(super) fn claude_status_line(app: &App, run: &ClaudeRun) -> Line<'static> {
    let mut spans = vec![
        Span::styled("Claude  ", theme::heading()),
        Span::styled(
            format!(
                "{} {}",
                theme::claude_glyph(run.state, app.tick),
                run.state.label()
            ),
            theme::claude(run.state),
        ),
    ];
    let mut facts = run.summary_facts(app.now);
    if run.state.is_finished()
        && let Some(finished) = run.finished_at
    {
        let age = timefmt::relative(app.now, finished);
        facts.push(if age == "now" {
            "just now".to_owned()
        } else {
            format!("{age} ago")
        });
    }
    for fact in facts {
        spans.push(Span::styled(" · ", theme::dim()));
        spans.push(Span::styled(fact, theme::dim()));
    }
    Line::from(spans)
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
    out.extend(
        snap.commits
            .iter()
            .take(limit)
            .map(|c| commit_line(app.now, c, width)),
    );
    out
}

/// `sha  age  subject`, the subject cut to fit `width`.
pub(super) fn commit_line(now: i64, commit: &CommitInfo, width: usize) -> Line<'static> {
    let age = timefmt::relative(now, commit.timestamp);
    let prefix = format!("{} {age:>4}  ", commit.sha);
    let subject = truncate(&commit.subject, width.saturating_sub(prefix.width())).into_owned();
    Line::from(vec![
        Span::styled(commit.sha.clone(), theme::sha()),
        Span::styled(format!(" {age:>4}  "), theme::dim()),
        Span::raw(subject),
    ])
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
    fn claude_section_for_finished_and_running_runs() {
        let app = test_support::app_with_claude();
        // feat/login: done.
        let done = text(&lines(
            &app,
            &app.worktrees[1],
            &app.meta_of(&app.worktrees[1].info.key),
            80,
        ));
        for needle in [
            "Claude  ✻ done · 3m 12s · 12 turns · $0.43 · just now",
            "prompt    Make the login flow",
            "  Result line 1",
            "  Result line 8",
            "  … 4 more lines",
            "⚠ 2 tool calls were denied",
            "C continues the session · c new prompt · x dismiss",
        ] {
            assert!(done.contains(needle), "missing {needle:?} in\n{done}");
        }
        assert!(!done.contains("Result line 9"), "{done}");

        // spike: running, shows the current activity.
        let running = text(&lines(
            &app,
            &app.worktrees[2],
            &app.meta_of(&app.worktrees[2].info.key),
            80,
        ));
        assert!(running.contains("running · 3m 20s"), "{running}");
        assert!(
            running.contains("now       Bash cargo test --workspace"),
            "{running}"
        );
        assert!(running.contains("x stops the run"), "{running}");

        // docs: no run, no section.
        let none = text(&lines(
            &app,
            &app.worktrees[4],
            &app.meta_of(&app.worktrees[4].info.key),
            80,
        ));
        assert!(!none.contains("Claude"), "{none}");
    }

    #[test]
    fn claude_section_interrupted_and_starting() {
        let mut app = test_support::app_with_claude();
        let mut run = test_support::claude_run(RunState::Interrupted);
        run.result = None;
        run.permission_denials = 0;
        app.claude.insert(app.worktrees[1].info.key.clone(), run);
        let out = text(&lines(
            &app,
            &app.worktrees[1],
            &WorktreeMeta::default(),
            80,
        ));
        assert!(out.contains("interrupted"), "{out}");
        assert!(out.contains("ended without reporting a result"), "{out}");

        // Starting (set through the real key flow) hides the old run.
        app.selected = 0; // feat/login
        app.handle_key(crossterm::event::KeyEvent::from(
            crossterm::event::KeyCode::Char('c'),
        ));
        app.handle_paste("go");
        app.handle_key(crossterm::event::KeyEvent::from(
            crossterm::event::KeyCode::Enter,
        ));
        assert!(app.claude_starting(&app.worktrees[1].info.key));
        let out = text(&lines(
            &app,
            &app.worktrees[1],
            &WorktreeMeta::default(),
            80,
        ));
        assert!(out.contains("starting…"), "{out}");
        assert!(!out.contains("interrupted"), "{out}");
    }

    #[test]
    fn no_selection_placeholder() {
        let mut app = test_support::app();
        app.view.clear();
        assert!(screen(&app, 120, 30).contains("No worktree selected"));
    }
}

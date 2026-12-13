//! Worktree list pane: one two-line card per entry of `App::view`.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, HighlightSpacing, List, ListItem};
use unicode_width::UnicodeWidthStr;

use super::{
    UiState, claude_badge, git_badges, pane_block, pr_badge, render_empty_state, spans_width,
    theme, truncate,
};
use crate::app::App;
use crate::model::Worktree;
use crate::timefmt;

/// Lines per card: name and badges, then the purpose.
pub(super) const ROW_HEIGHT: u16 = 2;
/// Bar in front of both lines of the selected card.
const HIGHLIGHT_SYMBOL: &str = "▌ ";
/// Columns taken by `pin icon␣` before the name; the purpose is indented
/// to line up with the name.
const PREFIX_WIDTH: usize = 4;
/// The name keeps at least this many columns before badges are dropped.
const MIN_NAME_WIDTH: usize = 12;
/// Activity column width (`11mo` is the longest `timefmt::relative` output).
const AGE_WIDTH: usize = 4;

/// Point `ui.list` at `app.selected` (`None` when the view is empty).
pub(super) fn sync_selection(app: &App, ui: &mut UiState) {
    if app.view.is_empty() {
        ui.list.select(None);
    } else {
        ui.list.select(Some(app.selected.min(app.view.len() - 1)));
    }
}

/// Render the list pane into `area`.
pub(super) fn render(frame: &mut Frame, area: Rect, app: &App, ui: &mut UiState, focused: bool) {
    let block = block(app, focused);
    let inner = block.inner(area);

    if app.view.is_empty() {
        frame.render_widget(block, area);
        render_empty(frame, inner, app);
        return;
    }

    let row_width = usize::from(inner.width).saturating_sub(HIGHLIGHT_SYMBOL.width());
    let selected = ui.list.selected();
    let items: Vec<ListItem> = app
        .view
        .iter()
        .filter_map(|&idx| app.worktrees.get(idx))
        .enumerate()
        .map(|(pos, wt)| {
            ListItem::new(Text::from(vec![
                row(app, wt, row_width, selected == Some(pos)),
                purpose_line(app, wt, row_width),
            ]))
        })
        .collect();
    // Keep the ListState in range if `view` referenced missing worktrees.
    if selected.is_some_and(|s| s >= items.len()) {
        ui.list.select(items.len().checked_sub(1));
    }

    let list = List::new(items)
        .block(block)
        .highlight_style(theme::row_selected())
        .highlight_symbol(Line::styled(
            HIGHLIGHT_SYMBOL,
            theme::selection_bar(focused),
        ))
        .repeat_highlight_symbol(true)
        .highlight_spacing(HighlightSpacing::Always);
    frame.render_stateful_widget(list, area, &mut ui.list);
}

/// Pane titled `Worktrees n/total`.
fn block(app: &App, focused: bool) -> Block<'static> {
    let count = if app.view.len() == app.worktrees.len() {
        format!("{} ", app.worktrees.len())
    } else {
        format!("{}/{} ", app.view.len(), app.worktrees.len())
    };
    pane_block(Line::from(vec![
        Span::styled(" Worktrees ", theme::pane_title(focused)),
        Span::styled(count, theme::dim()),
    ]))
}

/// Centred placeholder shown when the view is empty.
fn render_empty(frame: &mut Frame, inner: Rect, app: &App) {
    let filter = app.filter.value();
    let glyph = Span::styled("◇", theme::dim());
    if app.loading && app.worktrees.is_empty() {
        let spinner = Span::styled(theme::spinner(app.tick), theme::key());
        render_empty_state(frame, inner, spinner, "Loading worktrees…", None);
    } else if !filter.is_empty() {
        let message = format!("No worktrees match '{filter}'");
        render_empty_state(frame, inner, glyph, &message, Some(("esc", "clear")));
    } else if app.hide_done && !app.worktrees.is_empty() {
        let message = "All worktrees are done";
        render_empty_state(frame, inner, glyph, message, Some(("H", "show them")));
    } else {
        let message = "No worktrees";
        render_empty_state(frame, inner, glyph, message, Some(("n", "new worktree")));
    }
}

/// First line of a card: `★ ● name ……… +1 ~2 ↑3 🔒  3h`; the name is bold
/// when `selected`.
fn row(app: &App, wt: &Worktree, width: usize, selected: bool) -> Line<'static> {
    let meta = app.meta_of(&wt.info.key);
    let mut right = right_badges(app, wt);
    let mut right_w = spans_width(&right);
    let full_name = wt.display_name();
    if PREFIX_WIDTH + full_name.width().min(MIN_NAME_WIDTH) + 1 + right_w > width {
        right.clear();
        right_w = 0;
    }
    let right_room = if right_w > 0 { right_w + 1 } else { 0 };

    let mut spans = vec![
        if meta.pinned {
            Span::styled("★", theme::pin())
        } else {
            Span::raw(" ")
        },
        Span::raw(" "),
        Span::styled(meta.state.icon(), theme::state(meta.state)),
        Span::raw(" "),
    ];
    let name_room = width.saturating_sub(PREFIX_WIDTH + right_room);
    let name = truncate(&full_name, name_room).into_owned();
    let mut name_style = if wt.info.prunable.is_some() {
        theme::dim()
    } else {
        Style::new()
    };
    if selected {
        name_style = name_style.add_modifier(Modifier::BOLD);
    }
    spans.extend(highlighted(
        &name,
        &full_name,
        app.filter.value(),
        name_style,
    ));

    if right_w > 0 {
        let pad = width.saturating_sub(spans_width(&spans) + right_w);
        spans.push(Span::raw(" ".repeat(pad)));
        spans.extend(right);
    }
    Line::from(spans)
}

/// Second line of a card: the purpose, muted and lined up with the name, or
/// a placeholder so cards keep their shape.
fn purpose_line(app: &App, wt: &Worktree, width: usize) -> Line<'static> {
    let meta = app.meta_of(&wt.info.key);
    let room = width.saturating_sub(PREFIX_WIDTH);
    let indent = " ".repeat(PREFIX_WIDTH.min(width));
    if meta.purpose.is_empty() {
        return Line::from(vec![
            Span::raw(indent),
            Span::styled(
                truncate("no purpose", room).into_owned(),
                theme::dim().add_modifier(Modifier::ITALIC),
            ),
        ]);
    }
    Line::from(vec![
        Span::raw(indent),
        Span::styled(truncate(&meta.purpose, room).into_owned(), theme::label()),
    ])
}

/// Right-aligned part of a row: Claude badge, git badges, lock/prunable
/// markers, age.
fn right_badges(app: &App, wt: &Worktree) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    if let Some(badge) = pr_badge(app, wt) {
        spans.extend(badge);
        spans.push(Span::raw(" "));
    }
    if let Some(badge) = claude_badge(app, &wt.info.key) {
        spans.push(badge);
        spans.push(Span::raw(" "));
    }
    spans.extend(if wt.info.is_bare {
        vec![Span::styled("bare", theme::dim())]
    } else if wt.info.prunable.is_some() {
        vec![Span::styled("prunable", theme::error())]
    } else {
        git_badges(&wt.snapshot)
    });
    if wt.info.locked.is_some() {
        spans.push(Span::raw(" 🔒"));
    }
    let age = wt
        .snapshot
        .ready()
        .and_then(crate::model::GitSnapshot::last_activity)
        .map_or_default(|ts| timefmt::relative(app.now, ts));
    spans.push(Span::styled(format!(" {age:>AGE_WIDTH$}"), theme::dim()));
    spans
}

/// Split `shown` (a possibly truncated prefix of `full`) into spans, styling
/// the characters matched by the fuzzy `filter` with [`theme::matched`].
fn highlighted(shown: &str, full: &str, filter: &str, base: Style) -> Vec<Span<'static>> {
    let indices = if filter.trim().is_empty() {
        Vec::new()
    } else {
        crate::fuzzy::match_indices(filter, full).unwrap_or_default()
    };
    if indices.is_empty() {
        return vec![Span::styled(shown.to_owned(), base)];
    }
    let matched = base.patch(theme::matched());
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut current = String::new();
    let mut current_hit = false;
    for (i, ch) in shown.chars().enumerate() {
        let hit = u32::try_from(i).is_ok_and(|i| indices.binary_search(&i).is_ok());
        if hit != current_hit && !current.is_empty() {
            let style = if current_hit { matched } else { base };
            spans.push(Span::styled(std::mem::take(&mut current), style));
        }
        current_hit = hit;
        current.push(ch);
    }
    if !current.is_empty() {
        spans.push(Span::styled(
            current,
            if current_hit { matched } else { base },
        ));
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Input;
    use crate::ui::test_support::{self, screen};

    fn row_text(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn rows_show_names_purpose_and_badges() {
        let app = test_support::app();
        let s = screen(&app, 140, 30);
        assert!(s.contains("feat/login"), "{s}");
        assert!(s.contains("Implement the OAuth"), "{s}");
        assert!(s.contains("+1 ~2 ?1 ↑3 ↓1"), "{s}");
        assert!(s.contains("★"), "pin marker");
        assert!(s.contains("main"));
        assert!(s.contains("prunable"));
        assert!(
            s.contains("spike"),
            "detached worktree shown by directory name"
        );
        assert!(s.contains("⋯"), "pending snapshot");
        assert!(s.contains("3h"), "relative activity");
        assert!(s.contains("Worktrees 5"), "{s}");
    }

    #[test]
    fn row_fits_width_exactly() {
        let app = test_support::app();
        for width in [0, 1, 5, 10, 20, 37, 60, 100] {
            for wt in &app.worktrees {
                let line = row(&app, wt, width, false);
                if width >= PREFIX_WIDTH + MIN_NAME_WIDTH {
                    assert!(line.width() <= width, "{width}: {:?}", row_text(&line));
                }
            }
        }
        let line = row(&app, &app.worktrees[1], 80, false);
        assert_eq!(line.width(), 80, "right badges are flush right");
    }

    #[test]
    fn narrow_rows_drop_badges_then_purpose() {
        let app = test_support::app();
        let line = row_text(&row(&app, &app.worktrees[1], 24, false));
        assert!(line.contains("feat/login"), "{line}");
        assert!(!line.contains("↑3"), "{line}");
    }

    #[test]
    fn selection_synced_and_cleared_when_empty() {
        let mut app = test_support::app();
        let mut ui = UiState::default();
        app.selected = 2;
        sync_selection(&app, &mut ui);
        assert_eq!(ui.list.selected(), Some(2));
        app.selected = 99;
        sync_selection(&app, &mut ui);
        assert_eq!(ui.list.selected(), Some(4));
        app.view.clear();
        sync_selection(&app, &mut ui);
        assert_eq!(ui.list.selected(), None);
    }

    #[test]
    fn empty_states() {
        let mut app = test_support::app();
        app.worktrees.clear();
        app.view.clear();
        app.loading = true;
        assert!(screen(&app, 80, 24).contains("Loading worktrees…"));

        let mut app = test_support::app();
        app.view.clear();
        app.filter = Input::from("zzz");
        assert!(screen(&app, 80, 24).contains("No worktrees match 'zzz'"));
    }

    #[test]
    fn filtered_count_in_title() {
        let mut app = test_support::app();
        app.view = vec![1, 2];
        assert!(screen(&app, 120, 30).contains("Worktrees 2/5"));
    }

    #[test]
    fn highlight_splits_matches() {
        let base = Style::new();
        let spans = highlighted("feat/login", "feat/login", "", base);
        assert_eq!(spans.len(), 1);
        let spans = highlighted("feat/login", "feat/login", "login", base);
        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, "feat/login");
        assert!(
            spans
                .iter()
                .any(|s| s.content == "login" && s.style == base.patch(theme::matched()))
        );
    }

    #[test]
    fn highlight_on_truncated_name() {
        let spans = highlighted("feat…", "feat/login", "login", Style::new());
        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, "feat…");
    }
}

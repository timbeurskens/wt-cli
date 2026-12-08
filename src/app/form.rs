//! Modal form state. Text fields use [`tui_input::Input`].

use std::path::PathBuf;

use crossterm::event::{Event, KeyEvent};
pub use tui_input::Input;
use tui_input::InputRequest;
use tui_input::backend::crossterm::to_input_request;

use crate::claude::Resume;
use crate::meta::{WorkState, WorktreeMeta};
use crate::model::WorktreeKey;

/// Insert pasted text into a [`tui_input::Input`] at its cursor
/// (newlines/tabs become spaces, other control chars are dropped).
/// A `\r\n` pair counts as a single newline.
pub fn paste_into(input: &mut Input, text: &str) {
    let normalized = text.replace("\r\n", "\n");
    for c in normalized.chars() {
        let c = match c {
            '\n' | '\r' | '\t' => ' ',
            c if c.is_control() => continue,
            c => c,
        };
        input.handle(InputRequest::InsertChar(c));
    }
}

/// Feed a key to a [`tui_input::Input`] using tui-input's crossterm mapping.
/// Returns true if the input consumed the key (value or cursor changed, or
/// the key maps to an editing request).
pub fn edit_input(input: &mut Input, key: KeyEvent) -> bool {
    match to_input_request(&Event::Key(key)) {
        Some(req) => {
            input.handle(req);
            true
        }
        None => false,
    }
}

/// Fields of the metadata form, in Tab order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MetaField {
    #[default]
    Purpose,
    State,
    Tags,
    Link,
}

impl MetaField {
    const ORDER: [Self; 4] = [Self::Purpose, Self::State, Self::Tags, Self::Link];

    /// Next field in Tab order, wrapping.
    #[must_use]
    pub fn next(self) -> Self {
        cycle(&Self::ORDER, self, 1)
    }

    /// Previous field in Tab order, wrapping.
    #[must_use]
    pub fn prev(self) -> Self {
        cycle(&Self::ORDER, self, Self::ORDER.len() - 1)
    }
}

/// Edit purpose / state / tags / link of one worktree.
/// Keys: Tab/Down next field, Shift-Tab/Up previous, Left/Right or Space cycle
/// state when `State` is focused, Enter saves, Esc cancels.
#[derive(Debug, Clone)]
pub struct MetaForm {
    pub key: WorktreeKey,
    /// Display name of the worktree being edited.
    pub title: String,
    pub purpose: Input,
    pub state: WorkState,
    /// Comma separated.
    pub tags: Input,
    pub link: Input,
    pub focus: MetaField,
}

impl MetaForm {
    /// Form pre-filled from `meta`, focused on `Purpose`.
    pub fn new(key: WorktreeKey, title: String, meta: &WorktreeMeta) -> Self {
        Self {
            key,
            title,
            purpose: Input::new(meta.purpose.clone()),
            state: meta.state,
            tags: Input::new(meta.tags.join(", ")),
            link: Input::new(meta.link.clone().unwrap_or_default()),
            focus: MetaField::Purpose,
        }
    }

    /// The text input with focus (`None` while `State` is focused).
    pub fn focused_input(&self) -> Option<&Input> {
        match self.focus {
            MetaField::Purpose => Some(&self.purpose),
            MetaField::State => None,
            MetaField::Tags => Some(&self.tags),
            MetaField::Link => Some(&self.link),
        }
    }

    /// Mutable access to the text input with focus.
    pub fn focused_input_mut(&mut self) -> Option<&mut Input> {
        match self.focus {
            MetaField::Purpose => Some(&mut self.purpose),
            MetaField::State => None,
            MetaField::Tags => Some(&mut self.tags),
            MetaField::Link => Some(&mut self.link),
        }
    }
}

/// Fields of the new-worktree form, in Tab order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NewField {
    #[default]
    Branch,
    Base,
    Purpose,
}

impl NewField {
    const ORDER: [Self; 3] = [Self::Branch, Self::Base, Self::Purpose];

    /// Next field in Tab order, wrapping.
    #[must_use]
    pub fn next(self) -> Self {
        cycle(&Self::ORDER, self, 1)
    }

    /// Previous field in Tab order, wrapping.
    #[must_use]
    pub fn prev(self) -> Self {
        cycle(&Self::ORDER, self, Self::ORDER.len() - 1)
    }
}

/// Create a worktree. Keys: Tab/Down next field, Shift-Tab/Up previous;
/// while `Branch` is focused, Ctrl-n/Ctrl-p (or Down/Up when suggestions are
/// shown) move through `suggestions` and Tab accepts the highlighted one;
/// Enter submits, Esc cancels.
#[derive(Debug, Clone, Default)]
pub struct NewForm {
    pub branch: Input,
    /// Pre-filled with the default base.
    pub base: Input,
    pub purpose: Input,
    pub focus: NewField,
    /// Existing local branches fuzzy-matching `branch` (best first, at most 6,
    /// excluding branches already checked out in a worktree).
    pub suggestions: Vec<String>,
    /// Highlighted suggestion.
    pub suggestion: Option<usize>,
    /// Validation error from the last submit attempt.
    pub error: Option<String>,
}

impl NewForm {
    /// Maximum number of branch suggestions.
    pub const MAX_SUGGESTIONS: usize = 6;

    /// Empty form with `base` pre-filled.
    pub fn new(base: Option<&str>) -> Self {
        Self {
            base: Input::new(base.unwrap_or_default().to_owned()),
            ..Self::default()
        }
    }

    /// The text input with focus.
    pub fn focused_input(&self) -> &Input {
        match self.focus {
            NewField::Branch => &self.branch,
            NewField::Base => &self.base,
            NewField::Purpose => &self.purpose,
        }
    }

    /// Mutable access to the text input with focus.
    pub fn focused_input_mut(&mut self) -> &mut Input {
        match self.focus {
            NewField::Branch => &mut self.branch,
            NewField::Base => &mut self.base,
            NewField::Purpose => &mut self.purpose,
        }
    }

    /// Highlighted suggestion text, if any.
    pub fn highlighted(&self) -> Option<&str> {
        highlighted(&self.suggestions, self.suggestion)
    }

    /// Move the highlight down (`None` → first), clamped to the last entry.
    pub fn highlight_next(&mut self) {
        self.suggestion = highlight_next(&self.suggestions, self.suggestion);
    }

    /// Move the highlight up; moving up from the first entry clears it.
    pub fn highlight_prev(&mut self) {
        self.suggestion = highlight_prev(&self.suggestions, self.suggestion);
    }

    /// Replace the branch field with the highlighted suggestion.
    /// Returns false if nothing is highlighted.
    pub fn accept_suggestion(&mut self) -> bool {
        let Some(choice) = self.highlighted().map(str::to_owned) else {
            return false;
        };
        self.branch = Input::new(choice);
        self.suggestion = None;
        true
    }
}

/// Switch the branch checked out in one worktree. Typing filters the
/// existing branches; Ctrl-n/Ctrl-p (or Down/Up) highlight one and Tab
/// copies it into the input; Enter switches to the highlighted branch, else
/// to the typed one (created if needed); Esc cancels.
#[derive(Debug, Clone)]
pub struct SwitchForm {
    pub key: WorktreeKey,
    /// Display name of the worktree.
    pub title: String,
    pub path: PathBuf,
    /// Branch checked out now (`None`: detached HEAD).
    pub current: Option<String>,
    pub branch: Input,
    /// Local branches fuzzy-matching `branch` (best first, at most
    /// [`SwitchForm::MAX_SUGGESTIONS`], excluding branches checked out in a
    /// worktree).
    pub suggestions: Vec<String>,
    /// Highlighted suggestion.
    pub suggestion: Option<usize>,
    /// Validation error from the last submit attempt.
    pub error: Option<String>,
}

impl SwitchForm {
    /// Maximum number of branch suggestions.
    pub const MAX_SUGGESTIONS: usize = 8;

    /// Empty form for the worktree `key`.
    pub fn new(key: WorktreeKey, title: String, path: PathBuf, current: Option<String>) -> Self {
        Self {
            key,
            title,
            path,
            current,
            branch: Input::default(),
            suggestions: Vec::new(),
            suggestion: None,
            error: None,
        }
    }

    /// The branch Enter switches to: the highlighted one, else the typed one.
    pub fn choice(&self) -> &str {
        highlighted(&self.suggestions, self.suggestion)
            .unwrap_or_else(|| self.branch.value().trim())
    }

    /// See [`NewForm::highlight_next`].
    pub fn highlight_next(&mut self) {
        self.suggestion = highlight_next(&self.suggestions, self.suggestion);
    }

    /// See [`NewForm::highlight_prev`].
    pub fn highlight_prev(&mut self) {
        self.suggestion = highlight_prev(&self.suggestions, self.suggestion);
    }

    /// See [`NewForm::accept_suggestion`].
    pub fn accept_suggestion(&mut self) -> bool {
        let Some(choice) = highlighted(&self.suggestions, self.suggestion).map(str::to_owned)
        else {
            return false;
        };
        self.branch = Input::new(choice);
        self.suggestion = None;
        true
    }
}

/// Text of suggestion `index`, if any.
fn highlighted(suggestions: &[String], index: Option<usize>) -> Option<&str> {
    index.and_then(|i| suggestions.get(i)).map(String::as_str)
}

/// Highlight after moving down from `index` (`None` → first), clamped to
/// the last suggestion.
fn highlight_next(suggestions: &[String], index: Option<usize>) -> Option<usize> {
    let last = suggestions.len().checked_sub(1)?;
    Some(index.map_or(0, |i| (i + 1).min(last)))
}

/// Highlight after moving up from `index`; up from the first clears it.
fn highlight_prev(suggestions: &[String], index: Option<usize>) -> Option<usize> {
    match index {
        Some(0) | None => None,
        Some(i) => Some((i - 1).min(suggestions.len().saturating_sub(1))),
    }
}

/// Fields of the Claude prompt form, in Tab order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ClaudeField {
    #[default]
    Prompt,
    /// New session vs. continuing an earlier one.
    Session,
}

/// Run a Claude Code prompt in one worktree. Keys: Enter runs, Esc cancels;
/// when there is a session to continue, Tab/Shift-Tab (or Down/Up) switch
/// between the prompt and the session choice, which Left/Right or Space
/// toggle.
#[derive(Debug, Clone)]
pub struct ClaudeForm {
    pub key: WorktreeKey,
    /// Display name of the worktree.
    pub title: String,
    /// Directory claude runs in.
    pub path: PathBuf,
    pub prompt: Input,
    /// Session that can be continued: the previous run's, else (once found,
    /// see `Effect::FindClaudeSession`) the latest one in `path`.
    pub session: Option<Resume>,
    /// Continue `session` instead of starting a new one.
    pub continue_session: bool,
    pub focus: ClaudeField,
    /// Validation error from the last submit attempt.
    pub error: Option<String>,
}

impl ClaudeForm {
    /// Empty prompt focused; a new session unless the caller opts in.
    pub fn new(key: WorktreeKey, title: String, path: PathBuf, session: Option<String>) -> Self {
        Self {
            key,
            title,
            path,
            prompt: Input::default(),
            session: session.map(Resume::Id),
            continue_session: false,
            focus: ClaudeField::Prompt,
            error: None,
        }
    }

    /// Switch focus between the prompt and the session choice (only when a
    /// session can be continued).
    pub fn toggle_focus(&mut self) {
        self.focus = match self.focus {
            ClaudeField::Prompt if self.session.is_some() => ClaudeField::Session,
            _ => ClaudeField::Prompt,
        };
    }

    /// Session to resume when submitted.
    pub fn resume(&self) -> Option<Resume> {
        self.session.clone().filter(|_| self.continue_session)
    }
}

/// Element `step` positions after `current` in `order`, wrapping.
fn cycle<T: Copy + PartialEq>(order: &[T], current: T, step: usize) -> T {
    let i = order.iter().position(|f| *f == current).unwrap_or(0);
    order[(i + step) % order.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn paste_inserts_at_cursor_and_sanitizes() {
        let mut input = Input::new("ab".into()).with_cursor(1);
        paste_into(&mut input, "x\ny\tz\u{7}\r\nw");
        assert_eq!(input.value(), "ax y z wb");
        assert_eq!(input.cursor(), 8);
    }

    #[test]
    fn paste_unicode() {
        let mut input = Input::default();
        paste_into(&mut input, "héllo 🌍");
        assert_eq!(input.value(), "héllo 🌍");
    }

    #[test]
    fn edit_input_types_and_deletes() {
        let mut input = Input::default();
        assert!(edit_input(&mut input, key(KeyCode::Char('a'))));
        assert!(edit_input(
            &mut input,
            KeyEvent::new(KeyCode::Char('B'), KeyModifiers::SHIFT)
        ));
        assert_eq!(input.value(), "aB");
        assert!(edit_input(&mut input, key(KeyCode::Backspace)));
        assert_eq!(input.value(), "a");
        assert!(edit_input(&mut input, key(KeyCode::Left)));
        assert_eq!(input.cursor(), 0);
        assert!(edit_input(
            &mut input,
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL)
        ));
        assert_eq!(input.cursor(), 1);
        assert!(edit_input(
            &mut input,
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL)
        ));
        assert_eq!(input.value(), "");
    }

    #[test]
    fn edit_input_ignores_non_editing_keys() {
        let mut input = Input::new("x".into());
        assert!(!edit_input(&mut input, key(KeyCode::Tab)));
        assert!(!edit_input(&mut input, key(KeyCode::Up)));
        assert!(!edit_input(&mut input, key(KeyCode::Enter)));
        assert!(!edit_input(&mut input, key(KeyCode::Esc)));
        let mut release = key(KeyCode::Char('y'));
        release.kind = KeyEventKind::Release;
        assert!(!edit_input(&mut input, release));
        assert_eq!(input.value(), "x");
    }

    #[test]
    fn field_cycles_wrap() {
        assert_eq!(MetaField::Purpose.next(), MetaField::State);
        assert_eq!(MetaField::Link.next(), MetaField::Purpose);
        assert_eq!(MetaField::Purpose.prev(), MetaField::Link);
        assert_eq!(NewField::Branch.next(), NewField::Base);
        assert_eq!(NewField::Purpose.next(), NewField::Branch);
        assert_eq!(NewField::Branch.prev(), NewField::Purpose);
    }

    #[test]
    fn meta_form_prefill() {
        let meta = WorktreeMeta {
            purpose: "fix bug".into(),
            state: WorkState::Review,
            tags: vec!["a".into(), "b".into()],
            link: Some("https://x".into()),
            ..WorktreeMeta::default()
        };
        let f = MetaForm::new(WorktreeKey::Main, "main".into(), &meta);
        assert_eq!(f.purpose.value(), "fix bug");
        assert_eq!(f.state, WorkState::Review);
        assert_eq!(f.tags.value(), "a, b");
        assert_eq!(f.link.value(), "https://x");
        assert_eq!(f.focus, MetaField::Purpose);
    }

    #[test]
    fn claude_form_focus_and_resume() {
        let mut f = ClaudeForm::new(WorktreeKey::Main, "main".into(), PathBuf::from("/r"), None);
        f.toggle_focus();
        assert_eq!(f.focus, ClaudeField::Prompt, "no session to choose");
        f.continue_session = true;
        assert_eq!(f.resume(), None);

        let mut f = ClaudeForm::new(
            WorktreeKey::Main,
            "main".into(),
            PathBuf::from("/r"),
            Some("s1".into()),
        );
        assert_eq!(f.resume(), None, "new session by default");
        f.toggle_focus();
        assert_eq!(f.focus, ClaudeField::Session);
        f.continue_session = true;
        assert_eq!(f.resume(), Some(Resume::Id("s1".into())));
        f.toggle_focus();
        assert_eq!(f.focus, ClaudeField::Prompt);
    }

    #[test]
    fn suggestion_highlight_moves_and_accepts() {
        let mut f = NewForm::new(Some("main"));
        assert_eq!(f.base.value(), "main");
        f.highlight_next();
        assert_eq!(f.suggestion, None);
        f.suggestions = vec!["a".into(), "b".into()];
        f.highlight_next();
        assert_eq!(f.suggestion, Some(0));
        f.highlight_next();
        f.highlight_next();
        assert_eq!(f.suggestion, Some(1));
        f.highlight_prev();
        assert_eq!(f.suggestion, Some(0));
        f.highlight_prev();
        assert_eq!(f.suggestion, None);
        assert!(!f.accept_suggestion());
        f.highlight_next();
        f.highlight_next();
        assert!(f.accept_suggestion());
        assert_eq!(f.branch.value(), "b");
        assert_eq!(f.suggestion, None);
    }
}

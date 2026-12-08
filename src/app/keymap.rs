//! Normal-mode key bindings. The same table drives dispatch and the help
//! overlay, so they can never disagree.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// A user intent in normal mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    Quit,
    MoveUp,
    MoveDown,
    MoveTop,
    MoveBottom,
    PageUp,
    PageDown,
    /// Exit and `cd` into the selected worktree (via shell integration).
    Enter,
    Filter,
    ClearFilter,
    Refresh,
    CycleSort,
    ToggleHideDone,
    Help,
    NewWorktree,
    EditMeta,
    EditNotes,
    PickState,
    NextState,
    PrevState,
    TogglePin,
    Remove,
    ToggleLock,
    OpenEditor,
    OpenShell,
    CopyPath,
    OpenLink,
    Prune,
    /// Switch the branch checked out in the selected worktree.
    SwitchBranch,
    /// `git pull` in the selected worktree.
    Pull,
    /// Push the selected worktree's branch.
    Push,
    /// Rebase the selected worktree's branch onto the base branch.
    Rebase,
    /// Run a Claude Code prompt headlessly in the selected worktree.
    RunClaude,
    /// Open Claude Code interactively, resuming the last run's session.
    OpenClaude,
    /// Stop the running Claude run, or dismiss a finished one.
    StopClaude,
    /// Step through finished Claude runs with their diffs.
    Review,
    /// Merge the selected worktree's branch into another worktree.
    MergeInto,
    /// Remove worktrees whose work was merged (PR or local merge).
    CleanMerged,
    /// Set the workflow state the worktree's PR suggests.
    ApplyPrState,
}

/// Help-table entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Binding {
    /// Display form, e.g. `"j / ↓"`.
    pub keys: &'static str,
    pub action: Action,
    pub description: &'static str,
    /// Help section heading: "Navigate", "Worktree", "Git", "Organize",
    /// "Claude", "Review", "View", "General".
    pub group: &'static str,
}

const fn bind(
    keys: &'static str,
    action: Action,
    description: &'static str,
    group: &'static str,
) -> Binding {
    Binding {
        keys,
        action,
        description,
        group,
    }
}

const NAV: &str = "Navigate";
const WT: &str = "Worktree";
const GIT: &str = "Git";
const ORG: &str = "Organize";
const CLAUDE: &str = "Claude";
const REVIEW: &str = "Review";
const VIEW: &str = "View";
const GEN: &str = "General";

/// Every normal-mode binding, in help display order. Intended keys:
///
/// | keys | action |
/// |---|---|
/// | `j`/`↓`, `k`/`↑` | `MoveDown` / `MoveUp` |
/// | `g`/`Home`, `G`/`End` | `MoveTop` / `MoveBottom` |
/// | `Ctrl-u`/`PgUp`, `Ctrl-d`/`PgDn` | `PageUp` / `PageDown` |
/// | `Enter` | `Enter` (cd) |
/// | `/` | `Filter`, `Esc` `ClearFilter` |
/// | `n` | `NewWorktree`, `e` `EditMeta`, `N` `EditNotes` |
/// | `s` | `PickState`, `>`/`.` `NextState`, `<`/`,` `PrevState` |
/// | `p` | `TogglePin`, `l` `ToggleLock` |
/// | `d`/`Delete` | `Remove`, `P` `Prune` |
/// | `o` | `OpenEditor`, `t` `OpenShell`, `y` `CopyPath`, `u` `OpenLink` |
/// | `b` | `SwitchBranch`, `U` `Pull`, `^` `Push`, `B` `Rebase` |
/// | `c` | `RunClaude`, `C` `OpenClaude`, `x` `StopClaude` |
/// | `R` | `Review`, `m` `MergeInto`, `M` `CleanMerged`, `a` `ApplyPrState` |
/// | `r`/`F5` | `Refresh`, `S` `CycleSort`, `H` `ToggleHideDone` |
/// | `?` | `Help`, `q`/`Ctrl-c` `Quit` |
///
/// Key display tokens are separated by `" / "`; modifiers are written
/// `Ctrl-<char>`.
pub const BINDINGS: &[Binding] = &[
    bind("j / ↓", Action::MoveDown, "Move down", NAV),
    bind("k / ↑", Action::MoveUp, "Move up", NAV),
    bind("g / Home", Action::MoveTop, "Go to top", NAV),
    bind("G / End", Action::MoveBottom, "Go to bottom", NAV),
    bind("Ctrl-d / PgDn", Action::PageDown, "Page down", NAV),
    bind("Ctrl-u / PgUp", Action::PageUp, "Page up", NAV),
    bind("Enter", Action::Enter, "cd into worktree and exit", NAV),
    bind("n", Action::NewWorktree, "New worktree", WT),
    bind("d / Delete", Action::Remove, "Remove worktree", WT),
    bind("l", Action::ToggleLock, "Lock / unlock", WT),
    bind("o", Action::OpenEditor, "Open in editor", WT),
    bind("t", Action::OpenShell, "Open shell here", WT),
    bind("y", Action::CopyPath, "Copy path", WT),
    bind("u", Action::OpenLink, "Open link", WT),
    bind("P", Action::Prune, "Prune stale worktrees", WT),
    bind("b", Action::SwitchBranch, "Switch / create branch", GIT),
    bind("U", Action::Pull, "Pull from upstream", GIT),
    bind("^", Action::Push, "Push to the remote", GIT),
    bind("B", Action::Rebase, "Rebase onto the base branch", GIT),
    bind(
        "e",
        Action::EditMeta,
        "Edit purpose, state, tags, link",
        ORG,
    ),
    bind("N", Action::EditNotes, "Edit notes in editor", ORG),
    bind("s", Action::PickState, "Pick state", ORG),
    bind("> / .", Action::NextState, "Next state", ORG),
    bind("< / ,", Action::PrevState, "Previous state", ORG),
    bind("p", Action::TogglePin, "Pin / unpin", ORG),
    bind("c", Action::RunClaude, "Run a Claude prompt here", CLAUDE),
    bind(
        "C",
        Action::OpenClaude,
        "Open Claude (resumes the last run)",
        CLAUDE,
    ),
    bind("x", Action::StopClaude, "Stop / dismiss Claude run", CLAUDE),
    bind("R", Action::Review, "Review finished Claude runs", REVIEW),
    bind(
        "m",
        Action::MergeInto,
        "Merge into another worktree",
        REVIEW,
    ),
    bind(
        "M",
        Action::CleanMerged,
        "Clean up merged worktrees",
        REVIEW,
    ),
    bind(
        "a",
        Action::ApplyPrState,
        "Apply the state the PR suggests",
        REVIEW,
    ),
    bind("/", Action::Filter, "Filter", VIEW),
    bind("Esc", Action::ClearFilter, "Clear filter", VIEW),
    bind("S", Action::CycleSort, "Cycle sort order", VIEW),
    bind("H", Action::ToggleHideDone, "Show / hide done", VIEW),
    bind("r / F5", Action::Refresh, "Refresh", VIEW),
    bind("?", Action::Help, "Help", GEN),
    bind("q / Ctrl-c", Action::Quit, "Quit", GEN),
];

/// Map a key press in normal mode to an action. Ignores key *release*
/// events. Must agree with [`BINDINGS`].
///
/// Shift is ignored (terminals report `G` as `Shift+G` or as plain `G`);
/// any modifier other than Shift/Ctrl, or Ctrl on a key without a Ctrl
/// binding, yields `None`.
pub fn action_for(key: KeyEvent) -> Option<Action> {
    if key.kind == KeyEventKind::Release {
        return None;
    }
    let mods = key.modifiers.difference(KeyModifiers::SHIFT);
    if mods == KeyModifiers::CONTROL {
        return ctrl_action(key.code);
    }
    if !mods.is_empty() {
        return None;
    }
    plain_action(key.code)
}

fn ctrl_action(code: KeyCode) -> Option<Action> {
    let KeyCode::Char(c) = code else { return None };
    match c.to_ascii_lowercase() {
        'c' => Some(Action::Quit),
        'd' => Some(Action::PageDown),
        'u' => Some(Action::PageUp),
        _ => None,
    }
}

fn plain_action(code: KeyCode) -> Option<Action> {
    let action = match code {
        KeyCode::Char('j') | KeyCode::Down => Action::MoveDown,
        KeyCode::Char('k') | KeyCode::Up => Action::MoveUp,
        KeyCode::Char('g') | KeyCode::Home => Action::MoveTop,
        KeyCode::Char('G') | KeyCode::End => Action::MoveBottom,
        KeyCode::PageDown => Action::PageDown,
        KeyCode::PageUp => Action::PageUp,
        KeyCode::Enter => Action::Enter,
        KeyCode::Char('n') => Action::NewWorktree,
        KeyCode::Char('d') | KeyCode::Delete => Action::Remove,
        KeyCode::Char('l') => Action::ToggleLock,
        KeyCode::Char('o') => Action::OpenEditor,
        KeyCode::Char('t') => Action::OpenShell,
        KeyCode::Char('y') => Action::CopyPath,
        KeyCode::Char('u') => Action::OpenLink,
        KeyCode::Char('P') => Action::Prune,
        KeyCode::Char('b') => Action::SwitchBranch,
        KeyCode::Char('U') => Action::Pull,
        KeyCode::Char('^') => Action::Push,
        KeyCode::Char('B') => Action::Rebase,
        KeyCode::Char('e') => Action::EditMeta,
        KeyCode::Char('N') => Action::EditNotes,
        KeyCode::Char('s') => Action::PickState,
        KeyCode::Char('>' | '.') => Action::NextState,
        KeyCode::Char('<' | ',') => Action::PrevState,
        KeyCode::Char('p') => Action::TogglePin,
        KeyCode::Char('c') => Action::RunClaude,
        KeyCode::Char('C') => Action::OpenClaude,
        KeyCode::Char('x') => Action::StopClaude,
        KeyCode::Char('R') => Action::Review,
        KeyCode::Char('m') => Action::MergeInto,
        KeyCode::Char('M') => Action::CleanMerged,
        KeyCode::Char('a') => Action::ApplyPrState,
        KeyCode::Char('/') => Action::Filter,
        KeyCode::Esc => Action::ClearFilter,
        KeyCode::Char('S') => Action::CycleSort,
        KeyCode::Char('H') => Action::ToggleHideDone,
        KeyCode::Char('r') | KeyCode::F(5) => Action::Refresh,
        KeyCode::Char('?') => Action::Help,
        KeyCode::Char('q') => Action::Quit,
        _ => return None,
    };
    Some(action)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Parse one display token from `Binding::keys` into a key event.
    fn parse_token(token: &str) -> KeyEvent {
        let (code, mods) = if let Some(rest) = token.strip_prefix("Ctrl-") {
            let c = rest.chars().next().expect("ctrl char");
            (KeyCode::Char(c), KeyModifiers::CONTROL)
        } else {
            let code = match token {
                "↓" => KeyCode::Down,
                "↑" => KeyCode::Up,
                "Home" => KeyCode::Home,
                "End" => KeyCode::End,
                "PgUp" => KeyCode::PageUp,
                "PgDn" => KeyCode::PageDown,
                "Enter" => KeyCode::Enter,
                "Esc" => KeyCode::Esc,
                "Delete" => KeyCode::Delete,
                "F5" => KeyCode::F(5),
                t if t.chars().count() == 1 => KeyCode::Char(t.chars().next().unwrap()),
                other => panic!("unknown key token {other:?}"),
            };
            (code, KeyModifiers::NONE)
        };
        KeyEvent::new(code, mods)
    }

    fn tokens(b: &Binding) -> impl Iterator<Item = &'static str> {
        b.keys.split(" / ")
    }

    #[test]
    fn every_documented_key_dispatches_to_its_action() {
        for b in BINDINGS {
            for t in tokens(b) {
                assert_eq!(
                    action_for(parse_token(t)),
                    Some(b.action),
                    "key {t:?} of {b:?}"
                );
            }
        }
    }

    #[test]
    fn every_action_has_exactly_one_binding() {
        let mut seen = HashSet::new();
        for b in BINDINGS {
            assert!(
                seen.insert(b.action),
                "duplicate binding for {:?}",
                b.action
            );
        }
        assert_eq!(seen.len(), 39, "every Action variant must be bound");
    }

    #[test]
    fn no_key_token_is_bound_twice() {
        let mut seen = HashSet::new();
        for b in BINDINGS {
            for t in tokens(b) {
                assert!(seen.insert(t), "key {t:?} bound twice");
            }
        }
    }

    #[test]
    fn groups_are_known_and_contiguous() {
        let groups = [
            "Navigate", "Worktree", "Git", "Organize", "Claude", "Review", "View", "General",
        ];
        let mut order = Vec::new();
        for b in BINDINGS {
            assert!(groups.contains(&b.group), "unknown group {}", b.group);
            if order.last() != Some(&b.group) {
                assert!(
                    !order.contains(&b.group),
                    "group {} not contiguous",
                    b.group
                );
                order.push(b.group);
            }
        }
        assert_eq!(order, groups);
    }

    #[test]
    fn release_events_are_ignored() {
        for b in BINDINGS {
            for t in tokens(b) {
                let mut k = parse_token(t);
                k.kind = KeyEventKind::Release;
                assert_eq!(action_for(k), None);
            }
        }
    }

    #[test]
    fn repeat_events_dispatch() {
        let mut k = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE);
        k.kind = KeyEventKind::Repeat;
        assert_eq!(action_for(k), Some(Action::MoveDown));
    }

    #[test]
    fn shift_is_ignored_for_uppercase_and_symbols() {
        let k = KeyEvent::new(KeyCode::Char('G'), KeyModifiers::SHIFT);
        assert_eq!(action_for(k), Some(Action::MoveBottom));
        let k = KeyEvent::new(KeyCode::Char('>'), KeyModifiers::SHIFT);
        assert_eq!(action_for(k), Some(Action::NextState));
        let k = KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT);
        assert_eq!(action_for(k), Some(Action::Help));
    }

    #[test]
    fn other_modifiers_do_not_dispatch() {
        assert_eq!(
            action_for(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::ALT)),
            None
        );
        assert_eq!(
            action_for(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL)),
            None
        );
        assert_eq!(
            action_for(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE)),
            None
        );
        assert_eq!(
            action_for(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
            None
        );
    }

    #[test]
    fn ctrl_c_quits() {
        let k = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(action_for(k), Some(Action::Quit));
    }
}

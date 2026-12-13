//! The application state machine.
//!
//! [`App`] is a plain data structure plus pure transition functions:
//! [`App::handle_key`], [`App::handle_paste`] and [`App::handle_msg`] mutate
//! state and return [`Effect`]s for the runtime to execute. No I/O, no clock
//! reads (time arrives via [`Msg::Tick`]) — so the whole interaction model is
//! unit-testable without a terminal or a git repository.

pub mod action;
pub mod form;
pub mod keymap;
pub mod review;
mod sync;

use std::borrow::Cow;
use std::cmp::{Ordering, Reverse};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

pub use action::{Effect, Msg};
pub use form::{
    ClaudeField, ClaudeForm, Input, MetaField, MetaForm, NewField, NewForm, SwitchForm,
};
pub use keymap::{Action, BINDINGS, Binding};
pub use review::{
    GithubState, MergeForm, MergeTarget, RESULT_LINES, REVIEW_PAGE, ReviewMouse, ReviewView,
};

use crate::claude::{self, ClaudeRun, Resume, RunState};
use crate::config::{Config, PathContext, render_worktree_path};
use crate::fuzzy;
use crate::git::{NewWorktree, WorktreeInfo, validate_branch_name};
use crate::merge::CleanTarget;
use crate::meta::{MetaFile, WorkState, WorktreeMeta, parse_tags};
use crate::model::{GitSnapshot, Load, Worktree, WorktreeKey};
use crate::review::PublishRequest;
use crate::timefmt;
use form::{edit_input, paste_into};

/// Inline hint shown when confirming removal of a dirty worktree without force.
pub const DIRTY_HINT: &str = "uncommitted changes — press f to force";

/// How long a toast stays visible, in ticks (~4 ticks per second).
pub const TOAST_TICKS: u64 = 16;
/// Rows moved by `PageUp` / `PageDown`.
pub const PAGE: usize = 10;
/// Running Claude runs are re-read every this many ticks (~1 s).
pub const CLAUDE_POLL_TICKS: u64 = 4;

/// Claude state of one worktree as shown in the UI, see [`App::claude_status`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeStatus<'a> {
    /// A run is being started (its record is not read yet).
    Starting,
    /// The latest run.
    Run(&'a ClaudeRun),
}

/// List ordering.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SortKey {
    /// Pinned first, then by `WorkState` order, then most recent activity,
    /// then name. The main worktree always sorts first among equals.
    #[default]
    Smart,
    /// Most recent commit first (pending snapshots last).
    Recent,
    /// Display name, case-insensitive.
    Name,
    /// `WorkState` order, then name.
    State,
}

impl SortKey {
    #[must_use]
    pub fn next(self) -> Self {
        match self {
            Self::Smart => Self::Recent,
            Self::Recent => Self::Name,
            Self::Name => Self::State,
            Self::State => Self::Smart,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Smart => "smart",
            Self::Recent => "recent",
            Self::Name => "name",
            Self::State => "state",
        }
    }
}

/// Toast severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastLevel {
    Info,
    Success,
    Error,
}

/// Transient status-line message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    pub text: String,
    pub level: ToastLevel,
    /// Hidden once `App::tick >= until_tick`. Errors last 3× longer.
    pub until_tick: u64,
}

/// What a confirmation dialog will do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmKind {
    /// Remove a worktree. In the dialog: `f` toggles `force`, `b` toggles
    /// `delete_branch` (only if `branch` is Some), `y`/Enter confirms,
    /// `n`/Esc cancels. `force` and `delete_branch` start false. When
    /// `dirty` the dialog warns, and confirming without `force` is refused
    /// with an inline hint ("uncommitted changes — press f to force").
    Remove {
        key: WorktreeKey,
        name: String,
        path: PathBuf,
        branch: Option<String>,
        /// Snapshot reported uncommitted changes (or snapshot unknown → false).
        dirty: bool,
        force: bool,
        delete_branch: bool,
    },
    /// `git worktree prune` plus dropping metadata of vanished worktrees.
    /// `orphans` = number of metadata entries that would be dropped.
    Prune { orphans: usize },
    /// Stop the running Claude run of a worktree.
    StopClaude { key: WorktreeKey, name: String },
    /// Commit, push and open a PR for a worktree. `changes` uncommitted
    /// files get committed; `existing` is the number of an open PR that
    /// will be reused.
    Publish {
        key: WorktreeKey,
        name: String,
        req: PublishRequest,
        changes: usize,
        existing: Option<u64>,
    },
    /// Rebase a worktree's branch onto `onto` (the base branch).
    Rebase {
        key: WorktreeKey,
        name: String,
        path: PathBuf,
        onto: String,
    },
    /// Remove merged worktrees (and branches); `skipped` lists merged ones
    /// kept back, with the reason.
    CleanMerged {
        targets: Vec<CleanTarget>,
        skipped: Vec<(String, String)>,
    },
}

/// Interaction mode. Exactly one is active.
#[derive(Debug, Clone, Default)]
pub enum Mode {
    #[default]
    Normal,
    /// Typing into `App::filter`; Enter keeps the filter and returns to
    /// Normal, Esc clears it and returns to Normal, Up/Down move selection.
    Filter,
    /// Help overlay; any key closes it (j/k/↑/↓ scroll).
    Help {
        scroll: u16,
    },
    /// Choose a state: j/k/↑/↓ move, Enter applies, 1-6 apply directly,
    /// Esc cancels. `selected` indexes `WorkState::ALL`.
    StatePicker {
        selected: usize,
    },
    EditMeta(MetaForm),
    NewWorktree(NewForm),
    /// Prompt for a headless Claude run in one worktree.
    ClaudePrompt(ClaudeForm),
    /// Review queue: a finished Claude run's diff, with accept / follow-up /
    /// dismiss / discard actions.
    Review(ReviewView),
    /// Choose a target worktree and merge style.
    MergeInto(MergeForm),
    /// Pick or type the branch to check out in one worktree.
    SwitchBranch(SwitchForm),
    /// `hint` is an inline message (e.g. "worktree is dirty — press f").
    Confirm {
        kind: ConfirmKind,
        hint: Option<String>,
    },
}

/// Everything needed to construct an [`App`].
#[derive(Debug, Clone)]
pub struct AppInit {
    pub repo_name: String,
    pub path_ctx: PathContext,
    pub config: Config,
    /// Resolved default base for new branches (config or auto-detected).
    pub default_base: Option<String>,
    pub meta: MetaFile,
    pub now: i64,
    /// The repository has a remote (accept publishes a PR instead of
    /// merging locally; PRs are fetched).
    pub has_remote: bool,
}

/// Complete UI state.
#[derive(Debug, Clone)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent UI flags, not a state machine"
)]
pub struct App {
    pub repo_name: String,
    pub path_ctx: PathContext,
    pub config: Config,
    pub default_base: Option<String>,
    /// All worktrees in `git worktree list` order.
    pub worktrees: Vec<Worktree>,
    /// Single source of truth for metadata.
    pub meta: MetaFile,
    /// Local branches (most recent first) for new-worktree suggestions.
    pub branches: Vec<String>,
    /// Indices into `worktrees`: filtered + sorted. Recomputed by
    /// `App::rebuild_view` after any change to worktrees/meta/filter/sort.
    pub view: Vec<usize>,
    /// Position within `view` (clamped; 0 when `view` is empty).
    pub selected: usize,
    pub filter: Input,
    pub sort: SortKey,
    pub hide_done: bool,
    pub mode: Mode,
    pub toast: Option<Toast>,
    /// A worktree re-list is in flight.
    pub loading: bool,
    /// Label of a long-running mutation in flight (e.g. "Creating feat/x…").
    pub busy: Option<String>,
    /// Unix seconds, updated by `Msg::Tick`.
    pub now: i64,
    /// Tick counter, incremented by every `Msg::Tick`.
    pub tick: u64,
    /// Unix seconds of the last `Effect::ListWorktrees` emitted.
    pub last_refresh: i64,
    pub should_quit: bool,
    /// Set by `Action::Enter`: the runtime writes it to the cd-file on exit.
    pub exit_path: Option<PathBuf>,
    /// Key of a just-created worktree to select once it appears in a list.
    pending_select: Option<WorktreeKey>,
    /// Latest Claude run per worktree (absent: none).
    pub claude: HashMap<WorktreeKey, ClaudeRun>,
    /// Per-worktree Claude epoch, bumped by every start/stop/dismiss so that
    /// reads requested before the change are recognised as stale.
    claude_epochs: HashMap<WorktreeKey, u64>,
    /// Worktrees with a Claude read in flight (not re-requested meanwhile).
    claude_inflight: HashSet<WorktreeKey>,
    /// Worktrees whose Claude run is being started (other Claude actions
    /// and reads wait for `Msg::ClaudeStarted`).
    claude_starting: HashSet<WorktreeKey>,
    /// Pull requests fetched with `gh`.
    pub github: GithubState,
    /// See [`AppInit::has_remote`].
    pub has_remote: bool,
    /// Worktrees with a pull, rebase or branch switch in flight, with its
    /// label; nothing else may change their checkout meanwhile.
    syncing: HashMap<WorktreeKey, &'static str>,
    /// The modal / operation in progress was started from the review view
    /// at this worktree; the view re-opens once it is over (see
    /// [`App::return_to_review`]).
    review_origin: Option<WorktreeKey>,
    /// The work of `review_origin` was accepted: the view moves on to the
    /// next review entry instead of re-opening it.
    review_accepted: bool,
}

impl App {
    /// Fresh state: `loading = true`, `hide_done` from config, Normal mode.
    pub fn new(init: AppInit) -> Self {
        let hide_done = init.config.hide_done;
        Self {
            repo_name: init.repo_name,
            path_ctx: init.path_ctx,
            config: init.config,
            default_base: init.default_base,
            worktrees: Vec::new(),
            meta: init.meta,
            branches: Vec::new(),
            view: Vec::new(),
            selected: 0,
            filter: Input::default(),
            sort: SortKey::default(),
            hide_done,
            mode: Mode::Normal,
            toast: None,
            loading: true,
            busy: None,
            now: init.now,
            tick: 0,
            // The startup effects include a `ListWorktrees`.
            last_refresh: init.now,
            should_quit: false,
            exit_path: None,
            pending_select: None,
            claude: HashMap::new(),
            claude_epochs: HashMap::new(),
            claude_inflight: HashSet::new(),
            claude_starting: HashSet::new(),
            github: GithubState::default(),
            has_remote: init.has_remote,
            syncing: HashMap::new(),
            review_origin: None,
            review_accepted: false,
        }
    }

    /// Effects to run once at startup: `[ListWorktrees, LoadBranches]`,
    /// plus `LoadPrs` when PRs are enabled and there is a remote.
    pub fn startup_effects(&mut self) -> Vec<Effect> {
        let mut effects = vec![Effect::ListWorktrees, Effect::LoadBranches];
        effects.extend(self.load_prs(false));
        effects
    }

    /// Dispatch a key according to `self.mode`. Ctrl-c always quits.
    pub fn handle_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        if key.kind == KeyEventKind::Release {
            return Vec::new();
        }
        if is_ctrl_c(&key) {
            self.should_quit = true;
            return Vec::new();
        }
        // Each mode handler owns the mode value and puts back whatever mode
        // should follow (Normal unless it re-assigns `self.mode`).
        let mut effects = match std::mem::take(&mut self.mode) {
            Mode::Normal => keymap::action_for(key).map_or_default(|a| self.perform(a)),
            Mode::Filter => {
                self.key_filter(key);
                Vec::new()
            }
            Mode::Help { scroll } => {
                self.key_help(key, scroll);
                Vec::new()
            }
            Mode::StatePicker { selected } => self.key_state_picker(key, selected),
            Mode::EditMeta(form) => self.key_meta_form(key, form),
            Mode::NewWorktree(form) => self.key_new_form(key, form),
            Mode::ClaudePrompt(form) => self.key_claude_form(key, form),
            Mode::Review(view) => self.key_review(key, view),
            Mode::MergeInto(form) => self.key_merge_form(key, form),
            Mode::SwitchBranch(form) => self.key_switch_form(key, form),
            Mode::Confirm { kind, hint } => self.key_confirm(key, kind, hint),
        };
        effects.extend(self.return_to_review());
        effects
    }

    /// Bracketed paste: insert into the focused text input, if any.
    pub fn handle_paste(&mut self, text: &str) -> Vec<Effect> {
        let mut mode = std::mem::take(&mut self.mode);
        match &mut mode {
            Mode::Filter => {
                paste_into(&mut self.filter, text);
                self.filter_changed();
            }
            Mode::EditMeta(form) => {
                if let Some(input) = form.focused_input_mut() {
                    paste_into(input, text);
                }
            }
            Mode::NewWorktree(form) => {
                paste_into(form.focused_input_mut(), text);
                form.error = None;
                if form.focus == NewField::Branch {
                    self.update_suggestions(form);
                }
            }
            Mode::ClaudePrompt(form) => {
                if form.focus == ClaudeField::Prompt {
                    paste_into(&mut form.prompt, text);
                    form.error = None;
                }
            }
            Mode::SwitchBranch(form) => {
                paste_into(&mut form.branch, text);
                form.error = None;
                self.update_switch_suggestions(form);
            }
            Mode::Normal
            | Mode::Help { .. }
            | Mode::StatePicker { .. }
            | Mode::Confirm { .. }
            | Mode::Review(_)
            | Mode::MergeInto(_) => {}
        }
        self.mode = mode;
        Vec::new()
    }

    /// Apply a worker/runtime message.
    ///
    /// Key behaviours:
    /// - `Worktrees(Ok)`: replace the list, *keeping* existing snapshots for
    ///   entries whose key and path are unchanged (no flicker), keep the
    ///   selection on the same key, rebuild view, then emit `LoadSnapshots`
    ///   for every non-bare, non-prunable worktree. Clears `loading`.
    /// - `Snapshot`: store only if a worktree with that key *and* path exists.
    /// - `Created(Ok)`: upsert meta for the new key, emit `SaveMeta`,
    ///   `ListWorktrees`, `LoadBranches`; select the new worktree once it
    ///   appears (remember the key as pending selection); success toast.
    /// - `Removed(Ok)`: drop its meta, emit `SaveMeta` + `ListWorktrees`.
    /// - `Tick`: update `now`/`tick`, expire toasts, and emit `ListWorktrees`
    ///   when `refresh_interval_secs > 0`, not `loading`, not `busy`, and the
    ///   interval elapsed since `last_refresh`.
    /// - Errors → error toast (a finished mutation also clears `busy`).
    ///
    /// Additionally `Removed` (either outcome) also emits `LoadBranches`
    /// (the branch may have been deleted), and `FocusGained` re-lists unless
    /// a re-list or mutation is already in flight.
    ///
    /// Claude: `Worktrees(Ok)` also emits `LoadClaude` for every worktree and
    /// `Tick` re-reads running runs every [`CLAUDE_POLL_TICKS`]; `Claude`
    /// results are applied only if their epoch is current, and a run seen
    /// to finish raises a toast.
    pub fn handle_msg(&mut self, msg: Msg) -> Vec<Effect> {
        let mut effects = match msg {
            Msg::Worktrees(Ok(list)) => self.apply_worktrees(list),
            Msg::Worktrees(Err(e)) => {
                self.loading = false;
                self.error(format!("Listing worktrees failed: {e}"));
                Vec::new()
            }
            Msg::Snapshot { key, path, result } => {
                self.apply_snapshot(&key, &path, result);
                Vec::new()
            }
            Msg::Branches(Ok(branches)) => {
                self.branches = branches;
                self.refresh_open_suggestions();
                Vec::new()
            }
            Msg::Branches(Err(e)) => {
                self.error(format!("Listing branches failed: {e}"));
                Vec::new()
            }
            Msg::Created {
                result,
                meta,
                branch,
            } => self.apply_created(result, meta, &branch),
            Msg::Removed { key, name, result } => self.apply_removed(&key, &name, result),
            Msg::OpResult {
                label,
                result,
                refresh,
            } => self.apply_op_result(&label, result, refresh),
            Msg::NotesEdited { key, result } => self.apply_notes(&key, result),
            Msg::Meta(Ok(meta)) => {
                if meta != self.meta {
                    self.meta = meta;
                    self.rebuild_view();
                }
                Vec::new()
            }
            Msg::Meta(Err(e)) => {
                self.error(format!("Reading metadata failed: {e}"));
                Vec::new()
            }
            Msg::Claude { key, epoch, result } => self.apply_claude(key, epoch, result),
            Msg::ClaudeSession { key, found } => {
                self.apply_claude_session(&key, found);
                Vec::new()
            }
            Msg::ClaudeStarted { key, result } => self.apply_claude_started(key, result),
            Msg::ClaudeExited { key } => self.load_claude([key]).into_iter().collect(),
            Msg::Prs(result) => {
                self.apply_prs(result);
                Vec::new()
            }
            Msg::Diff { key, path, result } => {
                self.apply_diff(&key, &path, result);
                Vec::new()
            }
            Msg::Merged {
                key,
                target,
                target_branch,
                result,
            } => self.apply_merged(&key, &target, &target_branch, result),
            Msg::Published { key, result } => self.apply_published(&key, result),
            Msg::Synced { key, op, result } => self.apply_synced(&key, &op, result),
            Msg::Cleaned { removed, failed } => self.apply_cleaned(&removed, &failed),
            Msg::Tick { now } => self.apply_tick(now),
            Msg::FocusGained => {
                if self.loading || self.busy.is_some() {
                    Vec::new()
                } else {
                    self.refresh(false)
                }
            }
        };
        effects.extend(self.return_to_review());
        effects
    }

    /// Currently selected worktree, if any.
    pub fn selected(&self) -> Option<&Worktree> {
        self.view
            .get(self.selected)
            .and_then(|&i| self.worktrees.get(i))
    }

    /// Metadata for `key` (default if none stored).
    pub fn meta_of(&self, key: &WorktreeKey) -> Cow<'_, WorktreeMeta> {
        self.meta
            .get(key)
            .map_or_else(|| Cow::Owned(WorktreeMeta::default()), Cow::Borrowed)
    }

    /// Latest Claude run of `key`, if any.
    pub fn claude_of(&self, key: &WorktreeKey) -> Option<&ClaudeRun> {
        self.claude.get(key)
    }

    /// Whether a Claude run is being started in `key`.
    pub fn claude_starting(&self, key: &WorktreeKey) -> bool {
        self.claude_starting.contains(key)
    }

    /// What to show for Claude in `key`: a start in progress hides the
    /// previous run; `None` without either.
    pub fn claude_status(&self, key: &WorktreeKey) -> Option<ClaudeStatus<'_>> {
        if self.claude_starting(key) {
            Some(ClaudeStatus::Starting)
        } else {
            self.claude_of(key).map(ClaudeStatus::Run)
        }
    }

    /// Number of worktrees where Claude is starting or running.
    pub fn claude_active(&self) -> usize {
        let running = self
            .claude
            .iter()
            .filter(|(k, r)| r.is_running() && !self.claude_starting.contains(*k))
            .count();
        running + self.claude_starting.len()
    }

    /// Number of worktrees per state, indexed like `WorkState::ALL`
    /// (over all worktrees, ignoring filter/`hide_done`).
    pub fn state_counts(&self) -> [usize; WorkState::ALL.len()] {
        let mut counts = [0; WorkState::ALL.len()];
        for wt in &self.worktrees {
            let state = self.meta_of(&wt.info.key).state;
            if let Some(i) = WorkState::ALL.iter().position(|s| *s == state) {
                counts[i] += 1;
            }
        }
        counts
    }

    /// Validate a new-worktree form into a git request. Rules: branch must be
    /// non-empty and pass `git::validate_branch_name`; must not be
    /// checked out in an existing worktree; if it exists in `branches` →
    /// `create_branch = false`, else create from `base` (form base, or
    /// `default_base`, or HEAD if both empty). Path from
    /// `config::render_worktree_path(config.worktree_path, path_ctx, branch)`
    /// and must not equal an existing worktree path.
    ///
    /// Branch and base are trimmed of surrounding whitespace.
    pub fn plan_new(&self, form: &NewForm) -> Result<NewWorktree, String> {
        let branch = form.branch.value().trim();
        if branch.is_empty() {
            return Err("branch name is required".to_owned());
        }
        validate_branch_name(branch).map_err(|reason| format!("invalid branch name: {reason}"))?;
        if let Some(wt) = self
            .worktrees
            .iter()
            .find(|w| w.info.branch.as_deref() == Some(branch))
        {
            return Err(format!(
                "{branch} is already checked out at {}",
                wt.info.path.display()
            ));
        }
        let exists = self.branches.iter().any(|b| b == branch);
        let base = if exists {
            None
        } else {
            non_empty(form.base.value())
                .or_else(|| self.default_base.as_deref().and_then(non_empty))
        };
        let path = render_worktree_path(&self.config.worktree_path, &self.path_ctx, branch);
        if self.worktrees.iter().any(|w| w.info.path == path) {
            return Err(format!("{} is already a worktree", path.display()));
        }
        Ok(NewWorktree {
            path,
            branch: branch.to_owned(),
            create_branch: !exists,
            base,
        })
    }

    /// Recompute `view` from `worktrees`, `filter`, `hide_done`, `sort`,
    /// keeping the selection on the same worktree when possible.
    /// Filtering uses `fuzzy::score` against a haystack of display name,
    /// branch, purpose, tags (`#tag`), state name and path; when the filter
    /// is non-empty results are ordered by score (desc) instead of `sort`.
    /// `hide_done` hides all `Done` worktrees unless the filter is non-empty.
    ///
    /// Equal scores keep their `sort` order. If the selected worktree is no
    /// longer visible, the selection index is clamped instead.
    pub fn rebuild_view(&mut self) {
        let key = self.selected_key();
        self.rebuild_view_keeping(key.as_ref());
    }

    // ---------------------------------------------------------------- view

    fn rebuild_view_keeping(&mut self, target: Option<&WorktreeKey>) {
        let previous = self.selected;
        self.view = self.compute_view();
        let found = target.and_then(|k| {
            self.view
                .iter()
                .position(|&i| self.worktrees.get(i).is_some_and(|w| &w.info.key == k))
        });
        self.selected = found.unwrap_or_else(|| previous.min(self.view.len().saturating_sub(1)));
    }

    fn compute_view(&self) -> Vec<usize> {
        let query = self.filter.value();
        let filtering = !query.trim().is_empty();
        let mut rows: Vec<Row> = self
            .worktrees
            .iter()
            .enumerate()
            .filter_map(|(idx, wt)| {
                let meta = self.meta_of(&wt.info.key);
                let score = if filtering {
                    fuzzy::score(query, &haystack(wt, &meta))?
                } else if self.hide_done && meta.state == WorkState::Done {
                    return None;
                } else {
                    0
                };
                Some(Row {
                    idx,
                    score,
                    pinned: meta.pinned,
                    state: meta.state,
                    activity: wt.snapshot.ready().and_then(GitSnapshot::last_activity),
                    is_main: wt.info.is_main,
                    name: wt.display_name().to_lowercase(),
                })
            })
            .collect();
        let sort = self.sort;
        rows.sort_by(|a, b| compare_rows(sort, a, b));
        if filtering {
            // Stable: equal scores keep the `sort` order.
            rows.sort_by_key(|r| Reverse(r.score));
        }
        rows.into_iter().map(|r| r.idx).collect()
    }

    fn selected_key(&self) -> Option<WorktreeKey> {
        self.selected().map(|w| w.info.key.clone())
    }

    fn move_up(&mut self, n: usize) {
        self.selected = self.selected.saturating_sub(n);
    }

    fn move_down(&mut self, n: usize) {
        self.selected = self
            .selected
            .saturating_add(n)
            .min(self.view.len().saturating_sub(1));
    }

    fn filter_changed(&mut self) {
        self.rebuild_view();
        // Like any fuzzy finder: the best match is selected while typing.
        self.selected = 0;
    }

    // -------------------------------------------------------------- toasts

    fn toast(&mut self, level: ToastLevel, text: impl Into<String>) {
        let ticks = if level == ToastLevel::Error {
            TOAST_TICKS * 3
        } else {
            TOAST_TICKS
        };
        self.toast = Some(Toast {
            text: text.into(),
            level,
            until_tick: self.tick + ticks,
        });
    }

    fn info(&mut self, text: impl Into<String>) {
        self.toast(ToastLevel::Info, text);
    }

    fn success(&mut self, text: impl Into<String>) {
        self.toast(ToastLevel::Success, text);
    }

    /// Error toast. Leaves `busy` alone: the handlers that finish a mutation
    /// (`apply_created`, `apply_removed`, `apply_op_result`) clear it, and
    /// unrelated errors (e.g. a Claude read) must not.
    fn error(&mut self, text: impl Into<String>) {
        self.toast(ToastLevel::Error, text);
    }

    /// Success toast, or an info toast with `notes` appended when there
    /// are any (something fell back but the operation succeeded).
    fn success_with_notes(&mut self, text: String, notes: &[String]) {
        if notes.is_empty() {
            self.success(text);
        } else {
            self.info(format!("{text} — {}", notes.join("; ")));
        }
    }

    // ------------------------------------------------------- normal mode

    fn perform(&mut self, action: Action) -> Vec<Effect> {
        match action {
            Action::Quit => self.should_quit = true,
            Action::MoveUp => self.move_up(1),
            Action::MoveDown => self.move_down(1),
            Action::MoveTop => self.selected = 0,
            Action::MoveBottom => self.selected = self.view.len().saturating_sub(1),
            Action::PageUp => self.move_up(PAGE),
            Action::PageDown => self.move_down(PAGE),
            Action::Enter => self.enter(),
            Action::Filter => self.mode = Mode::Filter,
            Action::ClearFilter => {
                if !self.filter.value().is_empty() {
                    self.filter.reset();
                    self.rebuild_view();
                }
            }
            Action::Refresh => {
                let mut effects = self.refresh(true);
                effects.extend(self.load_prs(true));
                return effects;
            }
            Action::CycleSort => {
                self.sort = self.sort.next();
                self.rebuild_view();
                self.info(format!("Sort: {}", self.sort.label()));
            }
            Action::ToggleHideDone => {
                self.hide_done = !self.hide_done;
                self.rebuild_view();
                self.info(if self.hide_done {
                    "Hiding done worktrees"
                } else {
                    "Showing done worktrees"
                });
            }
            Action::Help => self.mode = Mode::Help { scroll: 0 },
            Action::NewWorktree => self.open_new_form(),
            Action::EditMeta => self.open_meta_form(),
            Action::EditNotes => return self.edit_notes(),
            Action::PickState => self.open_state_picker(),
            Action::NextState => return self.shift_state(WorkState::next),
            Action::PrevState => return self.shift_state(WorkState::prev),
            Action::TogglePin => return self.toggle_pin(),
            Action::Remove => self.open_remove(),
            Action::ToggleLock => return self.toggle_lock(),
            Action::OpenEditor => {
                return self
                    .selected_path()
                    .map(Effect::OpenEditor)
                    .into_iter()
                    .collect();
            }
            Action::OpenShell => {
                return self
                    .selected_path()
                    .map(Effect::OpenShell)
                    .into_iter()
                    .collect();
            }
            Action::CopyPath => return self.copy_path(),
            Action::OpenLink => return self.open_link(),
            Action::Prune => self.open_prune(),
            Action::SwitchBranch => self.open_switch(),
            Action::Pull => return self.pull_selected(),
            Action::Push => return self.push_selected(),
            Action::Rebase => self.open_rebase(),
            Action::RunClaude => return self.open_claude_form(),
            Action::OpenClaude => return self.open_claude(),
            Action::StopClaude => return self.stop_claude(),
            Action::Review => return self.open_review(),
            Action::MergeInto => return self.merge_selected(),
            Action::CleanMerged => self.open_clean_merged(),
            Action::ApplyPrState => return self.apply_pr_state(),
        }
        Vec::new()
    }

    fn selected_path(&self) -> Option<PathBuf> {
        self.selected().map(|w| w.info.path.clone())
    }

    fn enter(&mut self) {
        let Some(wt) = self.selected() else { return };
        if wt.info.prunable.is_some() {
            let name = wt.display_name();
            self.error(format!("{name}: worktree directory is missing (prunable)"));
            return;
        }
        self.exit_path = Some(wt.info.path.clone());
        self.should_quit = true;
    }

    fn refresh(&mut self, with_branches: bool) -> Vec<Effect> {
        self.loading = true;
        self.last_refresh = self.now;
        let mut effects = vec![Effect::ListWorktrees];
        if with_branches {
            effects.push(Effect::LoadBranches);
        }
        effects
    }

    fn open_new_form(&mut self) {
        let mut form = NewForm::new(self.default_base.as_deref());
        self.update_suggestions(&mut form);
        self.mode = Mode::NewWorktree(form);
    }

    fn open_meta_form(&mut self) {
        let Some(wt) = self.selected() else { return };
        let form = MetaForm::new(
            wt.info.key.clone(),
            wt.display_name(),
            &self.meta_of(&wt.info.key),
        );
        self.mode = Mode::EditMeta(form);
    }

    fn edit_notes(&mut self) -> Vec<Effect> {
        let Some(key) = self.selected_key() else {
            return Vec::new();
        };
        let initial = self.meta_of(&key).notes.clone();
        vec![Effect::EditNotes { key, initial }]
    }

    fn open_state_picker(&mut self) {
        let Some(key) = self.selected_key() else {
            return;
        };
        let state = self.meta_of(&key).state;
        let selected = WorkState::ALL.iter().position(|s| *s == state).unwrap_or(0);
        self.mode = Mode::StatePicker { selected };
    }

    /// Apply `f` to the stored metadata of `key`, save and rebuild the view.
    fn update_meta(&mut self, key: &WorktreeKey, f: impl FnOnce(&mut WorktreeMeta)) -> Vec<Effect> {
        let mut meta = self.meta.get_or_default(key);
        f(&mut meta);
        self.meta.upsert(key, meta, self.now);
        self.rebuild_view();
        vec![Effect::SaveMeta(self.meta.clone())]
    }

    fn set_selected_state(&mut self, state: WorkState) -> Vec<Effect> {
        let Some(wt) = self.selected() else {
            return Vec::new();
        };
        let (key, name) = (wt.info.key.clone(), wt.display_name());
        if self.meta_of(&key).state == state {
            return Vec::new();
        }
        let effects = self.update_meta(&key, |m| m.state = state);
        self.info(format!("{name} → {state}"));
        effects
    }

    fn shift_state(&mut self, step: fn(WorkState) -> WorkState) -> Vec<Effect> {
        let Some(key) = self.selected_key() else {
            return Vec::new();
        };
        let state = step(self.meta_of(&key).state);
        self.set_selected_state(state)
    }

    fn toggle_pin(&mut self) -> Vec<Effect> {
        let Some(wt) = self.selected() else {
            return Vec::new();
        };
        let (key, name) = (wt.info.key.clone(), wt.display_name());
        let pinned = !self.meta_of(&key).pinned;
        let effects = self.update_meta(&key, |m| m.pinned = pinned);
        self.info(if pinned {
            format!("Pinned {name}")
        } else {
            format!("Unpinned {name}")
        });
        effects
    }

    fn open_remove(&mut self) {
        if let Some(key) = self.selected_key() {
            self.open_remove_for(&key);
        }
    }

    /// Confirm dialog for removing `key` (refused for the main worktree).
    fn open_remove_for(&mut self, key: &WorktreeKey) {
        let Some(wt) = self.worktree(key) else {
            return;
        };
        if wt.info.is_main {
            self.error("The main worktree cannot be removed");
            return;
        }
        if let Some(why) = self.sync_running(key) {
            self.error(why);
            return;
        }
        let kind = ConfirmKind::Remove {
            key: wt.info.key.clone(),
            name: wt.display_name(),
            path: wt.info.path.clone(),
            branch: wt.info.branch.clone(),
            dirty: wt.snapshot.ready().is_some_and(|s| !s.status.is_clean()),
            force: false,
            delete_branch: false,
        };
        self.mode = Mode::Confirm { kind, hint: None };
    }

    fn toggle_lock(&mut self) -> Vec<Effect> {
        let Some(wt) = self.selected() else {
            return Vec::new();
        };
        if wt.info.is_main {
            self.error("The main worktree cannot be locked");
            return Vec::new();
        }
        let lock = if wt.info.locked.is_some() {
            None
        } else {
            Some(String::new())
        };
        vec![Effect::SetLock {
            path: wt.info.path.clone(),
            lock,
        }]
    }

    fn copy_path(&mut self) -> Vec<Effect> {
        let Some(path) = self.selected_path() else {
            return Vec::new();
        };
        let text = path.display().to_string();
        self.success(format!("Copied {text}"));
        vec![Effect::CopyToClipboard(text)]
    }

    fn open_link(&mut self) -> Vec<Effect> {
        let Some(key) = self.selected_key() else {
            return Vec::new();
        };
        let link = self
            .meta_of(&key)
            .link
            .as_deref()
            .and_then(non_empty)
            .or_else(|| {
                self.selected()
                    .and_then(|wt| self.pr_of(wt))
                    .map(|pr| pr.url.clone())
            });
        if let Some(url) = link {
            vec![Effect::OpenUrl(url)]
        } else {
            self.info("No link set — press e to add one");
            Vec::new()
        }
    }

    /// Keys that survive `git worktree prune` (listed and not prunable).
    fn live_keys(&self) -> Vec<WorktreeKey> {
        self.worktrees
            .iter()
            .filter(|w| w.info.prunable.is_none())
            .map(|w| w.info.key.clone())
            .collect()
    }

    fn open_prune(&mut self) {
        if self.worktrees.is_empty() {
            // A loaded repository always lists at least its main worktree;
            // pruning metadata against an empty list would drop everything.
            self.info("Worktree list not loaded yet");
            return;
        }
        let live: HashSet<WorktreeKey> = self.live_keys().into_iter().collect();
        let orphans = self
            .meta
            .worktrees
            .keys()
            .filter(|name| !live.contains(&WorktreeKey::Linked((*name).clone())))
            .count();
        self.mode = Mode::Confirm {
            kind: ConfirmKind::Prune { orphans },
            hint: None,
        };
    }

    // -------------------------------------------------------------- claude

    fn worktree(&self, key: &WorktreeKey) -> Option<&Worktree> {
        self.worktrees.iter().find(|w| &w.info.key == key)
    }

    fn name_of(&self, key: &WorktreeKey) -> String {
        self.worktree(key)
            .map_or_else(|| key.to_string(), Worktree::display_name)
    }

    fn claude_epoch(&self, key: &WorktreeKey) -> u64 {
        self.claude_epochs.get(key).copied().unwrap_or(0)
    }

    fn bump_claude_epoch(&mut self, key: &WorktreeKey) -> u64 {
        let epoch = self.claude_epochs.entry(key.clone()).or_insert(0);
        *epoch += 1;
        *epoch
    }

    /// `LoadClaude` for `keys`, skipping reads already in flight and runs
    /// being started (their state arrives with `Msg::ClaudeStarted`).
    fn load_claude(&mut self, keys: impl IntoIterator<Item = WorktreeKey>) -> Option<Effect> {
        let mut jobs = Vec::new();
        for key in keys {
            if self.claude_starting.contains(&key) || !self.claude_inflight.insert(key.clone()) {
                continue;
            }
            let epoch = self.claude_epoch(&key);
            jobs.push((key, epoch));
        }
        (!jobs.is_empty()).then_some(Effect::LoadClaude(jobs))
    }

    /// Info toast if Claude is being started in `key`; returns whether it is.
    fn refuse_while_starting(&mut self, key: &WorktreeKey, name: &str) -> bool {
        let starting = self.claude_starting(key);
        if starting {
            self.info(format!("Claude is starting in {name}…"));
        }
        starting
    }

    /// Selected worktree's key, name, path and last Claude session if a new
    /// Claude session can start there: it has a checkout and no run is
    /// starting or running. Otherwise a toast (`running` words the one for
    /// a running run) and `None`.
    fn idle_claude_target(
        &mut self,
        running: fn(&str) -> String,
    ) -> Option<(WorktreeKey, String, PathBuf, Option<String>)> {
        let wt = self.selected()?;
        let (key, name, path) = (wt.info.key.clone(), wt.display_name(), wt.info.path.clone());
        if !wt.info.has_checkout() {
            self.error(format!("{name}: there is no checkout to run Claude in"));
            return None;
        }
        if self.refuse_while_starting(&key, &name) {
            return None;
        }
        if let Some(why) = self.sync_running(&key) {
            self.error(why);
            return None;
        }
        let run = self.claude_of(&key);
        if run.is_some_and(ClaudeRun::is_running) {
            self.error(running(&name));
            return None;
        }
        let session = run.and_then(|r| r.session_id.clone());
        Some((key, name, path, session))
    }

    /// Open the prompt form. Without a previous run's session, look for one
    /// Claude Code saved for the worktree (interactive or started elsewhere).
    fn open_claude_form(&mut self) -> Vec<Effect> {
        let Some((key, name, path, session)) = self.idle_claude_target(|name| {
            format!("Claude is already running in {name} — press x to stop it")
        }) else {
            return Vec::new();
        };
        let find = session.is_none().then(|| Effect::FindClaudeSession {
            key: key.clone(),
            path: path.clone(),
        });
        self.mode = Mode::ClaudePrompt(ClaudeForm::new(key, name, path, session));
        find.into_iter().collect()
    }

    /// Offer to continue the latest session if the form that asked is still
    /// open and has nothing better to offer.
    fn apply_claude_session(&mut self, key: &WorktreeKey, found: bool) {
        if let Mode::ClaudePrompt(form) = &mut self.mode
            && found
            && form.key == *key
            && form.session.is_none()
        {
            form.session = Some(Resume::Latest);
        }
    }

    fn open_claude(&mut self) -> Vec<Effect> {
        self.idle_claude_target(|name| {
            format!("Claude is still running in {name} — wait for it or press x to stop it")
        })
        .map(|(_, _, path, session)| Effect::OpenClaude { path, session })
        .into_iter()
        .collect()
    }

    fn stop_claude(&mut self) -> Vec<Effect> {
        let Some(wt) = self.selected() else {
            return Vec::new();
        };
        let (key, name) = (wt.info.key.clone(), wt.display_name());
        if self.refuse_while_starting(&key, &name) {
            return Vec::new();
        }
        match self.claude_of(&key) {
            None => {
                self.info(format!("No Claude run in {name} — press c to start one"));
                Vec::new()
            }
            Some(run) if run.is_running() => {
                self.mode = Mode::Confirm {
                    kind: ConfirmKind::StopClaude { key, name },
                    hint: None,
                };
                Vec::new()
            }
            Some(_) => {
                self.info(format!("Dismissed the Claude run in {name}"));
                self.dismiss_run(&key).into_iter().collect()
            }
        }
    }

    fn key_claude_form(&mut self, key: KeyEvent, mut form: ClaudeForm) -> Vec<Effect> {
        let on_session = form.focus == ClaudeField::Session;
        match key.code {
            KeyCode::Esc => return Vec::new(),
            KeyCode::Enter => return self.submit_claude(form),
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Down | KeyCode::Up => form.toggle_focus(),
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if on_session => {
                form.continue_session = !form.continue_session;
            }
            _ if on_session => {}
            _ => {
                if edit_input(&mut form.prompt, key) {
                    form.error = None;
                }
            }
        }
        self.mode = Mode::ClaudePrompt(form);
        Vec::new()
    }

    fn submit_claude(&mut self, mut form: ClaudeForm) -> Vec<Effect> {
        let prompt = form.prompt.value().trim().to_owned();
        if prompt.is_empty() {
            form.error = Some("type a prompt for Claude".to_owned());
            self.mode = Mode::ClaudePrompt(form);
            return Vec::new();
        }
        let resume = form.resume();
        let ClaudeForm {
            key, title, path, ..
        } = form;
        self.bump_claude_epoch(&key);
        self.claude_starting.insert(key.clone());
        self.info(format!("Starting Claude in {title}…"));
        vec![Effect::StartClaude {
            key,
            path,
            prompt,
            resume,
        }]
    }

    /// Apply a Claude read. A run seen to finish raises a toast and
    /// re-loads that worktree's git snapshot (Claude probably edited files).
    fn apply_claude(
        &mut self,
        key: WorktreeKey,
        epoch: u64,
        result: Result<Option<ClaudeRun>, String>,
    ) -> Vec<Effect> {
        self.claude_inflight.remove(&key);
        if epoch != self.claude_epoch(&key) || self.claude_starting.contains(&key) {
            return Vec::new();
        }
        let mut effects = Vec::new();
        match result {
            Ok(Some(run)) => {
                let was_running = self.claude.get(&key).is_some_and(ClaudeRun::is_running);
                if was_running && run.state.is_finished() {
                    self.notify_claude_end(&key, &run);
                    if let Some(wt) = self
                        .worktrees
                        .iter()
                        .find(|w| w.info.key == key && w.info.has_checkout())
                    {
                        effects.push(Effect::LoadSnapshots(vec![(
                            key.clone(),
                            wt.info.path.clone(),
                        )]));
                    }
                }
                self.claude.insert(key, run);
            }
            Ok(None) => {
                self.claude.remove(&key);
            }
            Err(e) => {
                let name = self.name_of(&key);
                self.error(format!("Reading the Claude run in {name} failed: {e}"));
            }
        }
        effects
    }

    fn notify_claude_end(&mut self, key: &WorktreeKey, run: &ClaudeRun) {
        let name = self.name_of(key);
        let took = timefmt::duration(run.elapsed_secs(self.now));
        match run.state {
            RunState::Succeeded => self.success(format!("Claude finished in {name} ({took})")),
            RunState::Failed => {
                let reason = run
                    .result
                    .as_deref()
                    .map(claude::first_line)
                    .filter(|l| !l.is_empty())
                    .unwrap_or_else(|| "see the details pane".to_owned());
                self.error(format!("Claude failed in {name}: {reason}"));
            }
            RunState::Stopped => self.info(format!("Claude stopped in {name}")),
            RunState::Interrupted => {
                self.error(format!("The Claude run in {name} was interrupted"));
            }
            RunState::Running => {}
        }
    }

    fn apply_claude_started(
        &mut self,
        key: WorktreeKey,
        result: Result<ClaudeRun, String>,
    ) -> Vec<Effect> {
        self.claude_starting.remove(&key);
        let name = self.name_of(&key);
        match result {
            Ok(run) => {
                self.claude.insert(key, run);
                self.success(format!("Claude is working in {name}"));
                Vec::new()
            }
            Err(e) => {
                self.error(format!("Starting Claude in {name} failed: {e}"));
                // The previous run may have been cleared: resync.
                self.load_claude([key]).into_iter().collect()
            }
        }
    }

    // ---------------------------------------------------------- other modes

    fn key_filter(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                self.filter.reset();
                self.rebuild_view();
                return;
            }
            KeyCode::Enter => return,
            KeyCode::Up => self.move_up(1),
            KeyCode::Down => self.move_down(1),
            KeyCode::Char('p') if ctrl => self.move_up(1),
            KeyCode::Char('n') if ctrl => self.move_down(1),
            _ => {
                let before = self.filter.value().to_owned();
                if edit_input(&mut self.filter, key) && self.filter.value() != before {
                    self.filter_changed();
                }
            }
        }
        self.mode = Mode::Filter;
    }

    fn key_help(&mut self, key: KeyEvent, scroll: u16) {
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                self.mode = Mode::Help {
                    scroll: scroll.saturating_add(1),
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.mode = Mode::Help {
                    scroll: scroll.saturating_sub(1),
                }
            }
            _ => {}
        }
    }

    fn key_state_picker(&mut self, key: KeyEvent, selected: usize) -> Vec<Effect> {
        let n = WorkState::ALL.len();
        let selected = selected.min(n - 1);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {}
            KeyCode::Char('j') | KeyCode::Down => {
                self.mode = Mode::StatePicker {
                    selected: (selected + 1) % n,
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.mode = Mode::StatePicker {
                    selected: (selected + n - 1) % n,
                }
            }
            KeyCode::Enter => return self.set_selected_state(WorkState::ALL[selected]),
            KeyCode::Char(c) => match digit_index(c, n) {
                Some(i) => return self.set_selected_state(WorkState::ALL[i]),
                None => self.mode = Mode::StatePicker { selected },
            },
            _ => self.mode = Mode::StatePicker { selected },
        }
        Vec::new()
    }

    fn key_meta_form(&mut self, key: KeyEvent, mut form: MetaForm) -> Vec<Effect> {
        let on_state = form.focus == MetaField::State;
        match key.code {
            KeyCode::Esc => return Vec::new(),
            KeyCode::Enter => return self.submit_meta(&form),
            KeyCode::Tab | KeyCode::Down => form.focus = form.focus.next(),
            KeyCode::BackTab | KeyCode::Up => form.focus = form.focus.prev(),
            KeyCode::Left if on_state => form.state = form.state.prev(),
            KeyCode::Right | KeyCode::Char(' ') if on_state => form.state = form.state.next(),
            _ => {
                if let Some(input) = form.focused_input_mut() {
                    edit_input(input, key);
                }
            }
        }
        self.mode = Mode::EditMeta(form);
        Vec::new()
    }

    fn submit_meta(&mut self, form: &MetaForm) -> Vec<Effect> {
        let purpose = form.purpose.value().trim().to_owned();
        let tags = parse_tags(form.tags.value());
        let link = non_empty(form.link.value());
        let state = form.state;
        let effects = self.update_meta(&form.key, |m| {
            m.purpose = purpose;
            m.state = state;
            m.tags = tags;
            m.link = link;
        });
        self.success(format!("Saved {}", form.title));
        effects
    }

    fn key_new_form(&mut self, key: KeyEvent, mut form: NewForm) -> Vec<Effect> {
        let on_branch = form.focus == NewField::Branch;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let suggesting = on_branch && !form.suggestions.is_empty();
        match key.code {
            KeyCode::Esc => return Vec::new(),
            KeyCode::Enter => return self.submit_new(form),
            KeyCode::Tab if on_branch && form.accept_suggestion() => {
                form.error = None;
                self.update_suggestions(&mut form);
            }
            KeyCode::Char('n') if ctrl => {
                if on_branch {
                    form.highlight_next();
                }
            }
            KeyCode::Char('p') if ctrl => {
                if on_branch {
                    form.highlight_prev();
                }
            }
            KeyCode::Down if suggesting => form.highlight_next(),
            KeyCode::Up if suggesting && form.suggestion.is_some() => form.highlight_prev(),
            KeyCode::Tab | KeyCode::Down => form.focus = form.focus.next(),
            KeyCode::BackTab | KeyCode::Up => form.focus = form.focus.prev(),
            _ => {
                let before = form.focused_input().value().to_owned();
                if edit_input(form.focused_input_mut(), key)
                    && form.focused_input().value() != before
                {
                    form.error = None;
                    if on_branch {
                        self.update_suggestions(&mut form);
                    }
                }
            }
        }
        self.mode = Mode::NewWorktree(form);
        Vec::new()
    }

    fn submit_new(&mut self, mut form: NewForm) -> Vec<Effect> {
        match self.plan_new(&form) {
            Err(e) => {
                form.error = Some(e);
                self.mode = Mode::NewWorktree(form);
                Vec::new()
            }
            Ok(req) => {
                self.busy = Some(format!("Creating {}…", req.branch));
                let meta = WorktreeMeta {
                    purpose: form.purpose.value().trim().to_owned(),
                    state: WorkState::Active,
                    created_at: Some(self.now),
                    updated_at: Some(self.now),
                    ..WorktreeMeta::default()
                };
                vec![Effect::Create { req, meta }]
            }
        }
    }

    /// Recompute `form.suggestions`, see [`App::branch_suggestions`].
    fn update_suggestions(&self, form: &mut NewForm) {
        form.suggestions = self.branch_suggestions(form.branch.value(), NewForm::MAX_SUGGESTIONS);
        form.suggestion = None;
    }

    /// Up to `limit` of `self.branches` fuzzy-matching `query` (best first,
    /// ties keep recency order), excluding branches checked out in a
    /// worktree.
    fn branch_suggestions(&self, query: &str, limit: usize) -> Vec<String> {
        let checked_out: HashSet<&str> = self
            .worktrees
            .iter()
            .filter_map(|w| w.info.branch.as_deref())
            .collect();
        let mut scored: Vec<(u32, &String)> = self
            .branches
            .iter()
            .filter(|b| !checked_out.contains(b.as_str()))
            .filter_map(|b| fuzzy::score(query, b).map(|s| (s, b)))
            .collect();
        scored.sort_by_key(|&(score, _)| Reverse(score));
        scored
            .into_iter()
            .take(limit)
            .map(|(_, b)| b.clone())
            .collect()
    }

    fn refresh_open_suggestions(&mut self) {
        let mut mode = std::mem::take(&mut self.mode);
        match &mut mode {
            Mode::NewWorktree(form) => self.update_suggestions(form),
            Mode::SwitchBranch(form) => self.update_switch_suggestions(form),
            _ => {}
        }
        self.mode = mode;
    }

    fn key_confirm(
        &mut self,
        key: KeyEvent,
        mut kind: ConfirmKind,
        mut hint: Option<String>,
    ) -> Vec<Effect> {
        match key.code {
            KeyCode::Esc | KeyCode::Char('n' | 'N') => return Vec::new(),
            KeyCode::Enter | KeyCode::Char('y' | 'Y') => match kind {
                ConfirmKind::Remove {
                    dirty: true,
                    force: false,
                    ..
                } => hint = Some(DIRTY_HINT.to_owned()),
                ConfirmKind::Remove {
                    key,
                    name,
                    path,
                    branch,
                    force,
                    delete_branch,
                    ..
                } => {
                    self.busy = Some(format!("Removing {name}…"));
                    let delete_branch = branch.filter(|_| delete_branch);
                    return vec![Effect::Remove {
                        key,
                        name,
                        path,
                        force,
                        delete_branch,
                    }];
                }
                ConfirmKind::Prune { .. } => return self.confirm_prune(),
                ConfirmKind::StopClaude { key, .. } => {
                    let epoch = self.bump_claude_epoch(&key);
                    return vec![Effect::StopClaude { key, epoch }];
                }
                ConfirmKind::Publish { key, name, req, .. } => {
                    self.busy = Some(format!("Publishing {name}…"));
                    return vec![Effect::Publish { key, req }];
                }
                ConfirmKind::Rebase {
                    key,
                    name,
                    path,
                    onto,
                } => return self.confirm_rebase(key, &name, path, onto),
                ConfirmKind::CleanMerged { targets, .. } => return self.confirm_clean(targets),
            },
            KeyCode::Char('f') => {
                if let ConfirmKind::Remove { force, .. } = &mut kind {
                    *force = !*force;
                    hint = None;
                }
            }
            KeyCode::Char('b') => {
                if let ConfirmKind::Remove {
                    branch: Some(_),
                    delete_branch,
                    ..
                } = &mut kind
                {
                    *delete_branch = !*delete_branch;
                }
            }
            _ => {}
        }
        self.mode = Mode::Confirm { kind, hint };
        Vec::new()
    }

    fn confirm_prune(&mut self) -> Vec<Effect> {
        let live = self.live_keys();
        self.meta.retain_live(&live);
        self.busy = Some("Pruning…".to_owned());
        vec![Effect::Prune, Effect::SaveMeta(self.meta.clone())]
    }

    // ------------------------------------------------------------ messages

    fn apply_worktrees(&mut self, list: Vec<WorktreeInfo>) -> Vec<Effect> {
        self.loading = false;
        let previous = self.selected_key();
        let mut old: HashMap<(WorktreeKey, PathBuf), Load<GitSnapshot>> =
            std::mem::take(&mut self.worktrees)
                .into_iter()
                .map(|w| ((w.info.key, w.info.path), w.snapshot))
                .collect();
        self.worktrees = list
            .into_iter()
            .map(|info| {
                let snapshot = old
                    .remove(&(info.key.clone(), info.path.clone()))
                    .unwrap_or_default();
                Worktree { info, snapshot }
            })
            .collect();
        let target = match self.pending_select.take() {
            Some(k) if self.worktrees.iter().any(|w| w.info.key == k) => Some(k),
            pending => {
                // Not listed yet (e.g. a re-list that started before the
                // create finished): keep waiting.
                self.pending_select = pending;
                previous
            }
        };
        self.rebuild_view_keeping(target.as_ref());
        let jobs: Vec<(WorktreeKey, PathBuf)> = self
            .worktrees
            .iter()
            .filter(|w| w.info.has_checkout())
            .map(|w| (w.info.key.clone(), w.info.path.clone()))
            .collect();
        let mut effects = Vec::new();
        if !jobs.is_empty() {
            effects.push(Effect::LoadSnapshots(jobs));
        }
        let listed: Vec<WorktreeKey> = self.worktrees.iter().map(|w| w.info.key.clone()).collect();
        self.claude.retain(|k, _| listed.contains(k));
        effects.extend(self.load_claude(listed));
        effects
    }

    fn apply_snapshot(
        &mut self,
        key: &WorktreeKey,
        path: &std::path::Path,
        result: Result<GitSnapshot, String>,
    ) {
        let Some(wt) = self
            .worktrees
            .iter_mut()
            .find(|w| &w.info.key == key && w.info.path == path)
        else {
            return;
        };
        wt.snapshot = match result {
            Ok(snapshot) => Load::Ready(snapshot),
            Err(e) => Load::Failed(e),
        };
        // Activity feeds the smart/recent orderings.
        self.rebuild_view();
    }

    fn apply_created(
        &mut self,
        result: Result<(WorktreeKey, PathBuf), String>,
        meta: WorktreeMeta,
        branch: &str,
    ) -> Vec<Effect> {
        self.busy = None;
        match result {
            Ok((key, _path)) => {
                self.meta.upsert(&key, meta, self.now);
                self.pending_select = Some(key);
                self.success(format!("Created {branch}"));
                let mut effects = vec![Effect::SaveMeta(self.meta.clone())];
                effects.extend(self.refresh(true));
                effects
            }
            Err(e) => {
                self.error(format!("Creating {branch} failed: {e}"));
                Vec::new()
            }
        }
    }

    fn apply_removed(
        &mut self,
        key: &WorktreeKey,
        name: &str,
        result: Result<(), String>,
    ) -> Vec<Effect> {
        self.busy = None;
        match result {
            Ok(()) => {
                self.meta.remove(key);
                self.claude.remove(key);
                self.success(format!("Removed {name}"));
                let mut effects = vec![Effect::SaveMeta(self.meta.clone())];
                effects.extend(self.refresh(true));
                effects
            }
            Err(e) => {
                self.error(format!("Removing {name} failed: {e}"));
                // The removal may have partially succeeded: resync.
                self.refresh(true)
            }
        }
    }

    fn apply_op_result(
        &mut self,
        label: &str,
        result: Result<(), String>,
        refresh: bool,
    ) -> Vec<Effect> {
        self.busy = None;
        match result {
            // Success is self-evident: the user just left the program.
            Ok(()) if label == "shell" || label == "claude" => {}
            Ok(()) => self.success(format!("Done: {label}")),
            Err(e) => self.error(format!("{label} failed: {e}")),
        }
        if refresh {
            self.refresh(false)
        } else {
            Vec::new()
        }
    }

    fn apply_notes(&mut self, key: &WorktreeKey, result: Result<String, String>) -> Vec<Effect> {
        match result {
            Ok(text) => {
                let notes = text.trim_end().to_owned();
                if self.meta_of(key).notes == notes {
                    self.info("Notes unchanged");
                    return Vec::new();
                }
                let effects = self.update_meta(key, |m| m.notes = notes);
                self.success("Notes saved");
                effects
            }
            Err(e) => {
                self.error(format!("Editing notes failed: {e}"));
                Vec::new()
            }
        }
    }

    fn apply_tick(&mut self, now: i64) -> Vec<Effect> {
        self.now = now;
        self.tick += 1;
        if self
            .toast
            .as_ref()
            .is_some_and(|t| self.tick >= t.until_tick)
        {
            self.toast = None;
        }
        let interval = self.config.refresh_interval_secs;
        let due = interval > 0
            && !self.loading
            && self.busy.is_none()
            && now.saturating_sub(self.last_refresh) >= i64::try_from(interval).unwrap_or(i64::MAX);
        let mut effects = if due { self.refresh(false) } else { Vec::new() };
        if self.tick.is_multiple_of(CLAUDE_POLL_TICKS) {
            let mut running: Vec<WorktreeKey> = self
                .claude
                .iter()
                .filter(|(_, r)| r.is_running())
                .map(|(k, _)| k.clone())
                .collect();
            running.sort();
            effects.extend(self.load_claude(running));
        }
        effects.extend(self.pr_tick());
        effects
    }
}

/// Precomputed sort/filter keys of one visible worktree.
struct Row {
    idx: usize,
    score: u32,
    pinned: bool,
    state: WorkState,
    activity: Option<i64>,
    is_main: bool,
    /// Lowercased display name.
    name: String,
}

fn compare_rows(sort: SortKey, a: &Row, b: &Row) -> Ordering {
    // Newest first; `None` (pending snapshot) sorts last.
    let recent = || Reverse(a.activity).cmp(&Reverse(b.activity));
    let by_name = || {
        a.name
            .cmp(&b.name)
            .then_with(|| b.is_main.cmp(&a.is_main))
            .then_with(|| a.idx.cmp(&b.idx))
    };
    match sort {
        SortKey::Smart => b
            .pinned
            .cmp(&a.pinned)
            .then_with(|| a.state.cmp(&b.state))
            .then_with(recent)
            .then_with(|| b.is_main.cmp(&a.is_main))
            .then_with(by_name),
        SortKey::Recent => recent().then_with(by_name),
        SortKey::Name => by_name(),
        SortKey::State => a.state.cmp(&b.state).then_with(by_name),
    }
}

/// Text the filter is matched against.
fn haystack(wt: &Worktree, meta: &WorktreeMeta) -> String {
    let mut parts = vec![wt.display_name()];
    if let Some(branch) = &wt.info.branch {
        parts.push(branch.clone());
    }
    if !meta.purpose.is_empty() {
        parts.push(meta.purpose.clone());
    }
    parts.extend(meta.tags.iter().map(|t| format!("#{t}")));
    parts.push(meta.state.as_str().to_owned());
    parts.push(wt.info.path.display().to_string());
    parts.join(" ")
}

fn is_ctrl_c(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c' | 'C'))
}

/// `'1'` → `Some(0)` … for digits within `1..=n`.
fn digit_index(c: char, n: usize) -> Option<usize> {
    let d = usize::try_from(c.to_digit(10)?).ok()?;
    (1..=n).contains(&d).then(|| d - 1)
}

/// Trimmed owned copy of `s`, or `None` if blank.
fn non_empty(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_WORKTREE_PATH;
    use crate::git::{CommitInfo, StatusSummary};
    use crate::sync::SyncOp;
    use std::path::Path;

    const ROOT: &str = "/work/repo";

    fn ctx() -> PathContext {
        PathContext {
            repo_name: "repo".into(),
            repo_root: PathBuf::from(ROOT),
            home: None,
        }
    }

    fn new_app() -> App {
        App::new(AppInit {
            repo_name: "repo".into(),
            path_ctx: ctx(),
            config: Config::default(),
            default_base: Some("main".into()),
            meta: MetaFile::default(),
            now: 1_000,
            has_remote: false,
        })
    }

    fn main_info() -> WorktreeInfo {
        WorktreeInfo {
            key: WorktreeKey::Main,
            path: PathBuf::from(ROOT),
            head: Some("a".repeat(40)),
            branch: Some("main".into()),
            is_main: true,
            is_bare: false,
            is_detached: false,
            locked: None,
            prunable: None,
        }
    }

    fn lpath(name: &str) -> PathBuf {
        PathBuf::from(format!("/work/repo.worktrees/{name}"))
    }

    fn linked(name: &str) -> WorktreeInfo {
        WorktreeInfo {
            key: WorktreeKey::Linked(name.into()),
            path: lpath(name),
            branch: Some(name.into()),
            is_main: false,
            ..main_info()
        }
    }

    fn lkey(name: &str) -> WorktreeKey {
        WorktreeKey::Linked(name.into())
    }

    fn infos(names: &[&str]) -> Vec<WorktreeInfo> {
        let mut list = vec![main_info()];
        list.extend(names.iter().map(|n| linked(n)));
        list
    }

    /// App with the main worktree plus linked worktrees `names`.
    fn app_with(names: &[&str]) -> App {
        let mut app = new_app();
        app.handle_msg(Msg::Worktrees(Ok(infos(names))));
        check(&app);
        app
    }

    /// Selection invariant: in bounds, or 0 when the view is empty.
    fn check(app: &App) {
        if app.view.is_empty() {
            assert_eq!(app.selected, 0, "selection must be 0 on an empty view");
        } else {
            assert!(
                app.selected < app.view.len(),
                "selection {} out of {}",
                app.selected,
                app.view.len()
            );
        }
        assert!(app.view.iter().all(|&i| i < app.worktrees.len()));
    }

    #[track_caller]
    fn assert_empty<T: std::fmt::Debug>(v: &[T]) {
        assert_eq!(v.len(), 0, "expected empty, got {v:?}");
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn press(app: &mut App, code: KeyCode) -> Vec<Effect> {
        let fx = app.handle_key(key(code));
        check(app);
        fx
    }

    fn ch(app: &mut App, c: char) -> Vec<Effect> {
        press(app, KeyCode::Char(c))
    }

    fn type_str(app: &mut App, s: &str) {
        for c in s.chars() {
            ch(app, c);
        }
    }

    fn sel_name(app: &App) -> Option<String> {
        app.selected().map(Worktree::display_name)
    }

    fn names(app: &App) -> Vec<String> {
        app.view
            .iter()
            .map(|&i| app.worktrees[i].display_name())
            .collect()
    }

    fn select(app: &mut App, name: &str) {
        app.selected = app
            .view
            .iter()
            .position(|&i| app.worktrees[i].display_name() == name)
            .expect("visible");
    }

    fn snap(ts: i64, dirty: bool) -> GitSnapshot {
        GitSnapshot {
            status: StatusSummary {
                modified: u32::from(dirty),
                ..StatusSummary::default()
            },
            commits: vec![CommitInfo {
                sha: "abc".into(),
                subject: "s".into(),
                author: "t".into(),
                timestamp: ts,
            }],
            ahead_of_base: None,
        }
    }

    fn give_snapshot(app: &mut App, info: &WorktreeInfo, snapshot: GitSnapshot) {
        app.handle_msg(Msg::Snapshot {
            key: info.key.clone(),
            path: info.path.clone(),
            result: Ok(snapshot),
        });
        check(app);
    }

    fn set_meta(app: &mut App, key: &WorktreeKey, f: impl FnOnce(&mut WorktreeMeta)) {
        let mut m = app.meta.get_or_default(key);
        f(&mut m);
        app.meta.upsert(key, m, 1);
        app.rebuild_view();
    }

    fn state_of(app: &App, key: &WorktreeKey) -> WorkState {
        app.meta_of(key).state
    }

    fn toast_text(app: &App) -> String {
        app.toast.as_ref().map_or_default(|t| t.text.clone())
    }

    fn toast_level(app: &App) -> Option<ToastLevel> {
        app.toast.as_ref().map(|t| t.level)
    }

    // ------------------------------------------------------------ basics

    #[test]
    fn new_app_defaults() {
        let mut app = new_app();
        assert!(app.loading);
        assert!(!app.hide_done);
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(
            app.startup_effects(),
            vec![Effect::ListWorktrees, Effect::LoadBranches]
        );
        assert_eq!(app.last_refresh, 1_000);
        assert!(app.selected().is_none());
        check(&app);

        let init_cfg = Config {
            hide_done: true,
            ..Config::default()
        };
        let app = App::new(AppInit {
            repo_name: "r".into(),
            path_ctx: ctx(),
            config: init_cfg,
            default_base: None,
            meta: MetaFile::default(),
            now: 0,
            has_remote: false,
        });
        assert!(app.hide_done);
    }

    #[test]
    fn release_events_are_ignored() {
        let mut app = app_with(&["a"]);
        let mut k = key(KeyCode::Char('q'));
        k.kind = KeyEventKind::Release;
        assert_empty(&app.handle_key(k));
        assert!(!app.should_quit);
    }

    #[test]
    fn ctrl_c_quits_in_every_mode() {
        let app0 = app_with(&["a"]);
        let modes = vec![
            Mode::Normal,
            Mode::Filter,
            Mode::Help { scroll: 3 },
            Mode::StatePicker { selected: 2 },
            Mode::EditMeta(MetaForm::new(
                lkey("a"),
                "a".into(),
                &WorktreeMeta::default(),
            )),
            Mode::NewWorktree(NewForm::default()),
            Mode::Confirm {
                kind: ConfirmKind::Prune { orphans: 0 },
                hint: None,
            },
        ];
        for mode in modes {
            let mut app = app0.clone();
            app.mode = mode.clone();
            assert_empty(&app.handle_key(ctrl('c')));
            assert!(app.should_quit, "ctrl-c must quit in {mode:?}");
        }
    }

    #[test]
    fn q_quits_in_normal_but_types_in_filter() {
        let mut app = app_with(&["a"]);
        ch(&mut app, 'q');
        assert!(app.should_quit);

        let mut app = app_with(&["a"]);
        ch(&mut app, '/');
        ch(&mut app, 'q');
        assert!(!app.should_quit);
        assert_eq!(app.filter.value(), "q");
    }

    // -------------------------------------------------------- navigation

    #[test]
    fn navigation_on_empty_list() {
        let mut app = new_app();
        app.handle_msg(Msg::Worktrees(Ok(vec![])));
        for code in [
            KeyCode::Char('j'),
            KeyCode::Char('k'),
            KeyCode::Char('G'),
            KeyCode::Char('g'),
            KeyCode::PageDown,
            KeyCode::PageUp,
            KeyCode::Down,
            KeyCode::End,
        ] {
            assert_empty(&press(&mut app, code));
            assert_eq!(app.selected, 0);
        }
        assert_empty(&app.handle_key(ctrl('d')));
        check(&app);
        ch(&mut app, 'o');
        ch(&mut app, 'e');
        assert!(matches!(app.mode, Mode::Normal));
        assert_empty(&ch(&mut app, 'y'));
        assert_empty(&ch(&mut app, 'N'));
        assert_empty(&ch(&mut app, 'p'));
        assert_empty(&ch(&mut app, '>'));
        ch(&mut app, 'd');
        assert!(matches!(app.mode, Mode::Normal));
        press(&mut app, KeyCode::Enter);
        assert!(!app.should_quit);
        assert_eq!(app.exit_path, None);
    }

    #[test]
    fn navigation_on_single_item() {
        let mut app = app_with(&[]);
        for c in ['j', 'k', 'G', 'g'] {
            ch(&mut app, c);
            assert_eq!(app.selected, 0);
        }
        press(&mut app, KeyCode::PageDown);
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn navigation_clamps_on_many_items() {
        let mut app = app_with(&["a", "b", "c"]);
        assert_eq!(app.selected, 0);
        ch(&mut app, 'k');
        assert_eq!(app.selected, 0);
        ch(&mut app, 'j');
        press(&mut app, KeyCode::Down);
        assert_eq!(app.selected, 2);
        ch(&mut app, 'j');
        ch(&mut app, 'j');
        assert_eq!(app.selected, 3);
        ch(&mut app, 'g');
        assert_eq!(app.selected, 0);
        ch(&mut app, 'G');
        assert_eq!(app.selected, 3);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.selected, 2);
        app.handle_key(ctrl('u'));
        assert_eq!(app.selected, 0);
        app.handle_key(ctrl('d'));
        assert_eq!(app.selected, 3);
    }

    #[test]
    fn page_moves_by_page_size() {
        let names: Vec<String> = (0..15).map(|i| format!("w{i:02}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut app = app_with(&refs);
        assert_eq!(app.view.len(), 16);
        press(&mut app, KeyCode::PageDown);
        assert_eq!(app.selected, PAGE);
        press(&mut app, KeyCode::PageDown);
        assert_eq!(app.selected, 15);
        press(&mut app, KeyCode::PageUp);
        assert_eq!(app.selected, 5);
        press(&mut app, KeyCode::PageUp);
        assert_eq!(app.selected, 0);
    }

    // --------------------------------------------------- worktree list

    #[test]
    fn worktrees_msg_loads_snapshots_for_live_entries() {
        let mut app = new_app();
        let mut bare = main_info();
        bare.is_bare = true;
        bare.branch = None;
        let mut gone = linked("gone");
        gone.prunable = Some("gitdir file points to non-existent location".into());
        let fx = app.handle_msg(Msg::Worktrees(Ok(vec![bare, linked("a"), gone])));
        assert!(!app.loading);
        assert_eq!(
            fx,
            vec![
                Effect::LoadSnapshots(vec![(lkey("a"), lpath("a"))]),
                Effect::LoadClaude(vec![
                    (WorktreeKey::Main, 0),
                    (lkey("a"), 0),
                    (lkey("gone"), 0)
                ]),
            ]
        );
        assert_eq!(app.worktrees.len(), 3);
        assert!(app.worktrees.iter().all(|w| w.snapshot == Load::Pending));
    }

    #[test]
    fn worktrees_error_clears_loading_and_toasts() {
        let mut app = new_app();
        let fx = app.handle_msg(Msg::Worktrees(Err("boom".into())));
        assert_empty(&fx);
        assert!(!app.loading);
        assert_eq!(toast_level(&app), Some(ToastLevel::Error));
        assert!(toast_text(&app).contains("boom"));
    }

    #[test]
    fn refresh_keeps_snapshots_for_unchanged_entries() {
        let mut app = app_with(&["a", "b"]);
        give_snapshot(&mut app, &linked("a"), snap(10, false));
        give_snapshot(&mut app, &linked("b"), snap(20, false));
        give_snapshot(&mut app, &main_info(), snap(30, false));
        // `b` moved to another path: its snapshot must be dropped.
        let mut moved = linked("b");
        moved.path = PathBuf::from("/elsewhere/b");
        app.handle_msg(Msg::Worktrees(Ok(vec![main_info(), linked("a"), moved])));
        let by_name = |n: &str| {
            app.worktrees
                .iter()
                .find(|w| w.display_name() == n)
                .unwrap()
                .snapshot
                .clone()
        };
        assert_eq!(by_name("a"), Load::Ready(snap(10, false)));
        assert_eq!(by_name("main"), Load::Ready(snap(30, false)));
        assert_eq!(by_name("b"), Load::Pending);
    }

    #[test]
    fn refresh_keeps_selection_by_key() {
        let mut app = app_with(&["b", "c"]);
        select(&mut app, "c");
        // A new worktree sorts before `c`; selection must follow `c`.
        app.handle_msg(Msg::Worktrees(Ok(infos(&["a", "b", "c"]))));
        check(&app);
        assert_eq!(sel_name(&app).as_deref(), Some("c"));
    }

    #[test]
    fn selection_clamps_when_selected_entry_vanishes() {
        let mut app = app_with(&["a", "b"]);
        ch(&mut app, 'G');
        assert_eq!(sel_name(&app).as_deref(), Some("b"));
        app.handle_msg(Msg::Worktrees(Ok(infos(&["a"]))));
        check(&app);
        assert_eq!(sel_name(&app).as_deref(), Some("a"));
        app.handle_msg(Msg::Worktrees(Ok(vec![])));
        check(&app);
        assert!(app.selected().is_none());
    }

    #[test]
    fn snapshot_with_stale_path_or_unknown_key_is_ignored() {
        let mut app = app_with(&["a"]);
        app.handle_msg(Msg::Snapshot {
            key: lkey("a"),
            path: PathBuf::from("/old/a"),
            result: Ok(snap(1, true)),
        });
        app.handle_msg(Msg::Snapshot {
            key: lkey("zzz"),
            path: lpath("zzz"),
            result: Ok(snap(1, true)),
        });
        assert!(app.worktrees.iter().all(|w| w.snapshot == Load::Pending));
        app.handle_msg(Msg::Snapshot {
            key: lkey("a"),
            path: lpath("a"),
            result: Err("bad".into()),
        });
        let a = app
            .worktrees
            .iter()
            .find(|w| w.info.key == lkey("a"))
            .unwrap();
        assert_eq!(a.snapshot, Load::Failed("bad".into()));
    }

    // ------------------------------------------------------------ filter

    #[test]
    fn filter_narrows_and_enter_keeps_it() {
        let mut app = app_with(&["feat-login", "fix-crash", "docs"]);
        ch(&mut app, '/');
        assert!(matches!(app.mode, Mode::Filter));
        type_str(&mut app, "login");
        assert_eq!(names(&app), vec!["feat-login"]);
        assert_eq!(app.selected, 0);
        press(&mut app, KeyCode::Enter);
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.filter.value(), "login");
        assert_eq!(names(&app), vec!["feat-login"]);
        // Esc in normal mode clears the filter.
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.filter.value(), "");
        assert_eq!(app.view.len(), 4);
        assert_eq!(sel_name(&app).as_deref(), Some("feat-login"));
    }

    #[test]
    fn filter_esc_clears_and_backspace_widens() {
        let mut app = app_with(&["feat-login", "fix-crash"]);
        ch(&mut app, '/');
        type_str(&mut app, "crash");
        assert_eq!(names(&app), vec!["fix-crash"]);
        press(&mut app, KeyCode::Backspace);
        assert!(matches!(app.mode, Mode::Filter));
        assert_eq!(app.filter.value(), "cras");
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.filter.value(), "");
        assert_eq!(app.view.len(), 3);
    }

    #[test]
    fn filter_without_matches_is_empty_and_safe() {
        let mut app = app_with(&["a"]);
        ch(&mut app, '/');
        type_str(&mut app, "qqqqxx");
        assert_empty(&app.view);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Enter);
        ch(&mut app, 'j');
        press(&mut app, KeyCode::Enter);
        assert!(!app.should_quit);
    }

    #[test]
    fn filter_mode_arrows_move_selection() {
        let mut app = app_with(&["a", "b"]);
        ch(&mut app, '/');
        press(&mut app, KeyCode::Down);
        assert_eq!(app.selected, 1);
        app.handle_key(ctrl('n'));
        assert_eq!(app.selected, 2);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.selected, 2);
        press(&mut app, KeyCode::Up);
        app.handle_key(ctrl('p'));
        assert_eq!(app.selected, 0);
        assert!(matches!(app.mode, Mode::Filter));
        assert_eq!(app.filter.value(), "");
    }

    #[test]
    fn filter_matches_purpose_tags_and_state() {
        let mut app = app_with(&["feat-login", "fix-crash", "docs"]);
        set_meta(&mut app, &lkey("docs"), |m| {
            m.tags = vec!["ui".into()];
            m.purpose = "Write the handbook".into();
        });
        set_meta(&mut app, &lkey("fix-crash"), |m| {
            m.state = WorkState::Blocked;
        });
        ch(&mut app, '/');
        type_str(&mut app, "handbook");
        assert_eq!(names(&app), vec!["docs"]);
        press(&mut app, KeyCode::Esc);
        ch(&mut app, '/');
        type_str(&mut app, "#ui");
        assert_eq!(names(&app), vec!["docs"]);
        press(&mut app, KeyCode::Esc);
        ch(&mut app, '/');
        type_str(&mut app, "blocked");
        assert_eq!(names(&app), vec!["fix-crash"]);
    }

    // ----------------------------------------------------- sort / hide

    /// main(Active,100) a(Review) b(Active,300) c(Active,500) d(Paused,pinned)
    fn sort_fixture() -> App {
        let mut app = app_with(&["a", "b", "c", "d"]);
        set_meta(&mut app, &lkey("a"), |m| m.state = WorkState::Review);
        set_meta(&mut app, &lkey("d"), |m| {
            m.state = WorkState::Paused;
            m.pinned = true;
        });
        give_snapshot(&mut app, &main_info(), snap(100, false));
        give_snapshot(&mut app, &linked("b"), snap(300, false));
        give_snapshot(&mut app, &linked("c"), snap(500, false));
        app
    }

    #[test]
    fn sort_orders() {
        let mut app = sort_fixture();
        assert_eq!(app.sort, SortKey::Smart);
        assert_eq!(names(&app), vec!["d", "c", "b", "main", "a"]);
        ch(&mut app, 'S');
        assert_eq!(app.sort, SortKey::Recent);
        assert_eq!(toast_text(&app), "Sort: recent");
        assert_eq!(names(&app), vec!["c", "b", "main", "a", "d"]);
        ch(&mut app, 'S');
        assert_eq!(app.sort, SortKey::Name);
        assert_eq!(names(&app), vec!["a", "b", "c", "d", "main"]);
        ch(&mut app, 'S');
        assert_eq!(app.sort, SortKey::State);
        assert_eq!(names(&app), vec!["b", "c", "main", "a", "d"]);
        ch(&mut app, 'S');
        assert_eq!(app.sort, SortKey::Smart);
    }

    #[test]
    fn sort_keeps_selection() {
        let mut app = sort_fixture();
        select(&mut app, "a");
        ch(&mut app, 'S');
        assert_eq!(sel_name(&app).as_deref(), Some("a"));
    }

    #[test]
    fn smart_sort_puts_main_first_among_equals() {
        let app = app_with(&["aaa"]);
        assert_eq!(names(&app), vec!["main", "aaa"]);
    }

    #[test]
    fn name_sort_is_case_insensitive() {
        let mut app = app_with(&["Zeta", "alpha", "beta"]);
        app.sort = SortKey::Name;
        app.rebuild_view();
        assert_eq!(names(&app), vec!["alpha", "beta", "main", "Zeta"]);
    }

    #[test]
    fn hide_done_hides_unless_filtering() {
        let mut app = app_with(&["shipped", "wip"]);
        set_meta(&mut app, &lkey("shipped"), |m| m.state = WorkState::Done);
        assert_eq!(app.view.len(), 3);
        ch(&mut app, 'H');
        assert!(app.hide_done);
        assert_eq!(toast_text(&app), "Hiding done worktrees");
        assert_eq!(names(&app), vec!["main", "wip"]);
        ch(&mut app, '/');
        type_str(&mut app, "shipped");
        assert_eq!(names(&app), vec!["shipped"]);
        press(&mut app, KeyCode::Esc);
        assert_eq!(names(&app), vec!["main", "wip"]);
        ch(&mut app, 'H');
        assert_eq!(toast_text(&app), "Showing done worktrees");
        assert_eq!(app.view.len(), 3);
    }

    #[test]
    fn hiding_selected_done_entry_keeps_selection_in_bounds() {
        let mut app = app_with(&["x"]);
        set_meta(&mut app, &lkey("x"), |m| m.state = WorkState::Done);
        ch(&mut app, 'G');
        ch(&mut app, 'H');
        check(&app);
        assert_eq!(app.view.len(), 1);
    }

    #[test]
    fn state_counts_cover_all_worktrees() {
        let mut app = sort_fixture();
        app.hide_done = true;
        set_meta(&mut app, &lkey("b"), |m| m.state = WorkState::Done);
        // Active: main, c; Review: a; Paused: d; Done: b.
        assert_eq!(app.state_counts(), [2, 1, 0, 0, 1, 1]);
    }

    // ----------------------------------------------------- simple actions

    #[test]
    fn enter_sets_exit_path_and_quits() {
        let mut app = app_with(&["a"]);
        ch(&mut app, 'j');
        assert_empty(&press(&mut app, KeyCode::Enter));
        assert!(app.should_quit);
        assert_eq!(app.exit_path, Some(lpath("a")));
    }

    #[test]
    fn enter_on_prunable_worktree_is_refused() {
        let mut app = new_app();
        let mut gone = linked("gone");
        gone.prunable = Some(String::new());
        app.handle_msg(Msg::Worktrees(Ok(vec![gone])));
        press(&mut app, KeyCode::Enter);
        assert!(!app.should_quit);
        assert_eq!(toast_level(&app), Some(ToastLevel::Error));
    }

    #[test]
    fn refresh_lists_and_loads_branches() {
        let mut app = app_with(&["a"]);
        app.handle_msg(Msg::Tick { now: 1_005 });
        let fx = ch(&mut app, 'r');
        assert_eq!(fx, vec![Effect::ListWorktrees, Effect::LoadBranches]);
        assert!(app.loading);
        assert_eq!(app.last_refresh, 1_005);
        assert_eq!(
            press(&mut app, KeyCode::F(5)),
            vec![Effect::ListWorktrees, Effect::LoadBranches]
        );
    }

    #[test]
    fn open_editor_shell_copy_path() {
        let mut app = app_with(&["a"]);
        ch(&mut app, 'j');
        assert_eq!(ch(&mut app, 'o'), vec![Effect::OpenEditor(lpath("a"))]);
        assert_eq!(ch(&mut app, 't'), vec![Effect::OpenShell(lpath("a"))]);
        let fx = ch(&mut app, 'y');
        assert_eq!(
            fx,
            vec![Effect::CopyToClipboard("/work/repo.worktrees/a".into())]
        );
        assert_eq!(toast_level(&app), Some(ToastLevel::Success));
        assert!(toast_text(&app).contains("/work/repo.worktrees/a"));
    }

    #[test]
    fn open_link_with_and_without_link() {
        let mut app = app_with(&["a"]);
        ch(&mut app, 'j');
        assert_empty(&ch(&mut app, 'u'));
        assert_eq!(toast_level(&app), Some(ToastLevel::Info));
        set_meta(&mut app, &lkey("a"), |m| {
            m.link = Some("https://example.com/1".into());
        });
        assert_eq!(
            ch(&mut app, 'u'),
            vec![Effect::OpenUrl("https://example.com/1".into())]
        );
    }

    #[test]
    fn edit_notes_emits_effect_with_current_notes() {
        let mut app = app_with(&["a"]);
        ch(&mut app, 'j');
        set_meta(&mut app, &lkey("a"), |m| m.notes = "old".into());
        assert_eq!(
            ch(&mut app, 'N'),
            vec![Effect::EditNotes {
                key: lkey("a"),
                initial: "old".into()
            }]
        );
    }

    #[test]
    fn meta_reloaded_from_disk_replaces_state() {
        let mut app = app_with(&["a", "b"]);
        select(&mut app, "a");
        let mut disk = app.meta.clone();
        let mut b = disk.get_or_default(&lkey("b"));
        b.pinned = true;
        b.purpose = "set from the CLI".into();
        disk.upsert(&lkey("b"), b, 2_000);

        let fx = app.handle_msg(Msg::Meta(Ok(disk.clone())));
        assert_empty(&fx);
        assert_eq!(app.meta, disk);
        assert_eq!(app.meta_of(&lkey("b")).purpose, "set from the CLI");
        // The view is re-sorted (pinned first) and the selection stays on "a".
        assert_eq!(names(&app)[0], "b");
        assert_eq!(sel_name(&app).as_deref(), Some("a"));
        check(&app);

        let fx = app.handle_msg(Msg::Meta(Err("bad toml".into())));
        assert_empty(&fx);
        assert_eq!(app.meta, disk, "a failed reload keeps the current metadata");
        assert_eq!(toast_level(&app), Some(ToastLevel::Error));
    }

    #[test]
    fn notes_edited_updates_meta() {
        let mut app = app_with(&["a"]);
        app.now = 5_000;
        let fx = app.handle_msg(Msg::NotesEdited {
            key: lkey("a"),
            result: Ok("new notes\n\n".into()),
        });
        assert_eq!(app.meta_of(&lkey("a")).notes, "new notes");
        assert_eq!(app.meta_of(&lkey("a")).updated_at, Some(5_000));
        assert_eq!(fx, vec![Effect::SaveMeta(app.meta.clone())]);
        // Unchanged content: nothing to save.
        let fx = app.handle_msg(Msg::NotesEdited {
            key: lkey("a"),
            result: Ok("new notes\n".into()),
        });
        assert_empty(&fx);
        let fx = app.handle_msg(Msg::NotesEdited {
            key: lkey("a"),
            result: Err("editor died".into()),
        });
        assert_empty(&fx);
        assert_eq!(toast_level(&app), Some(ToastLevel::Error));
    }

    #[test]
    fn next_prev_state_and_pin_save_meta() {
        let mut app = app_with(&["a"]);
        ch(&mut app, 'j');
        app.now = 2_000;
        let fx = ch(&mut app, '>');
        assert_eq!(state_of(&app, &lkey("a")), WorkState::Review);
        assert_eq!(fx, vec![Effect::SaveMeta(app.meta.clone())]);
        assert_eq!(app.meta_of(&lkey("a")).updated_at, Some(2_000));
        ch(&mut app, '.');
        assert_eq!(state_of(&app, &lkey("a")), WorkState::Blocked);
        ch(&mut app, '<');
        ch(&mut app, ',');
        assert_eq!(state_of(&app, &lkey("a")), WorkState::Active);
        ch(&mut app, ',');
        assert_eq!(state_of(&app, &lkey("a")), WorkState::Done);

        let fx = ch(&mut app, 'p');
        assert!(app.meta_of(&lkey("a")).pinned);
        assert_eq!(fx, vec![Effect::SaveMeta(app.meta.clone())]);
        assert_eq!(toast_text(&app), "Pinned a");
        // Pinned sorts first; selection follows the key.
        assert_eq!(names(&app)[0], "a");
        assert_eq!(sel_name(&app).as_deref(), Some("a"));
        ch(&mut app, 'p');
        assert!(!app.meta_of(&lkey("a")).pinned);
    }

    #[test]
    fn toggle_lock() {
        let mut app = app_with(&["a"]);
        assert_empty(&ch(&mut app, 'l'));
        assert_eq!(toast_level(&app), Some(ToastLevel::Error));
        ch(&mut app, 'j');
        assert_eq!(
            ch(&mut app, 'l'),
            vec![Effect::SetLock {
                path: lpath("a"),
                lock: Some(String::new())
            }]
        );
        let mut locked = linked("a");
        locked.locked = Some("usb".into());
        app.handle_msg(Msg::Worktrees(Ok(vec![main_info(), locked])));
        assert_eq!(
            ch(&mut app, 'l'),
            vec![Effect::SetLock {
                path: lpath("a"),
                lock: None
            }]
        );
    }

    #[test]
    fn help_scrolls_and_any_key_closes() {
        let mut app = app_with(&[]);
        ch(&mut app, '?');
        assert!(matches!(app.mode, Mode::Help { scroll: 0 }));
        ch(&mut app, 'j');
        press(&mut app, KeyCode::Down);
        assert!(matches!(app.mode, Mode::Help { scroll: 2 }));
        ch(&mut app, 'k');
        ch(&mut app, 'k');
        ch(&mut app, 'k');
        assert!(matches!(app.mode, Mode::Help { scroll: 0 }));
        ch(&mut app, 'x');
        assert!(matches!(app.mode, Mode::Normal));
        assert!(!app.should_quit);
    }

    // -------------------------------------------------------- state picker

    #[test]
    fn state_picker_flow() {
        let mut app = app_with(&["a"]);
        ch(&mut app, 'j');
        set_meta(&mut app, &lkey("a"), |m| m.state = WorkState::Blocked);
        ch(&mut app, 's');
        assert!(matches!(app.mode, Mode::StatePicker { selected: 2 }));
        ch(&mut app, 'j');
        assert!(matches!(app.mode, Mode::StatePicker { selected: 3 }));
        ch(&mut app, 'x');
        assert!(matches!(app.mode, Mode::StatePicker { selected: 3 }));
        let fx = press(&mut app, KeyCode::Enter);
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(state_of(&app, &lkey("a")), WorkState::Planned);
        assert_eq!(fx, vec![Effect::SaveMeta(app.meta.clone())]);
    }

    #[test]
    fn state_picker_wraps_digits_and_cancel() {
        let mut app = app_with(&["a"]);
        ch(&mut app, 'j');
        ch(&mut app, 's');
        assert!(matches!(app.mode, Mode::StatePicker { selected: 0 }));
        ch(&mut app, 'k');
        assert!(matches!(app.mode, Mode::StatePicker { selected: 5 }));
        press(&mut app, KeyCode::Down);
        assert!(matches!(app.mode, Mode::StatePicker { selected: 0 }));
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(state_of(&app, &lkey("a")), WorkState::Active);

        ch(&mut app, 's');
        ch(&mut app, '7');
        assert!(matches!(app.mode, Mode::StatePicker { .. }));
        ch(&mut app, '0');
        assert!(matches!(app.mode, Mode::StatePicker { .. }));
        ch(&mut app, '2');
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(state_of(&app, &lkey("a")), WorkState::Review);
        // Re-applying the same state is a no-op.
        ch(&mut app, 's');
        assert_empty(&ch(&mut app, '2'));
    }

    // ----------------------------------------------------------- meta form

    #[test]
    fn meta_form_prefill_tab_order_and_save() {
        let mut app = app_with(&["a"]);
        ch(&mut app, 'j');
        set_meta(&mut app, &lkey("a"), |m| {
            m.purpose = "old".into();
            m.tags = vec!["x".into()];
            m.link = Some("https://l".into());
            m.notes = "keep me".into();
        });
        ch(&mut app, 'e');
        let Mode::EditMeta(form) = &app.mode else {
            panic!("meta form")
        };
        assert_eq!(form.key, lkey("a"));
        assert_eq!(form.title, "a");
        assert_eq!(form.purpose.value(), "old");
        assert_eq!(form.tags.value(), "x");
        assert_eq!(form.link.value(), "https://l");

        let focus = |app: &App| match &app.mode {
            Mode::EditMeta(f) => f.focus,
            _ => panic!("meta form"),
        };
        type_str(&mut app, " stuff");
        press(&mut app, KeyCode::Tab);
        assert_eq!(focus(&app), MetaField::State);
        ch(&mut app, ' ');
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Left);
        // Active → Review → Blocked → Review
        press(&mut app, KeyCode::Down);
        assert_eq!(focus(&app), MetaField::Tags);
        app.handle_key(ctrl('u'));
        type_str(&mut app, "#ui, api ui");
        press(&mut app, KeyCode::Tab);
        assert_eq!(focus(&app), MetaField::Link);
        app.handle_key(ctrl('u'));
        type_str(&mut app, "   ");
        press(&mut app, KeyCode::Tab);
        assert_eq!(focus(&app), MetaField::Purpose);
        press(&mut app, KeyCode::BackTab);
        assert_eq!(focus(&app), MetaField::Link);
        press(&mut app, KeyCode::Up);
        assert_eq!(focus(&app), MetaField::Tags);

        app.now = 7_000;
        let fx = press(&mut app, KeyCode::Enter);
        assert!(matches!(app.mode, Mode::Normal));
        let m = app.meta_of(&lkey("a")).into_owned();
        assert_eq!(m.purpose, "old stuff");
        assert_eq!(m.state, WorkState::Review);
        assert_eq!(m.tags, vec!["ui".to_owned(), "api".to_owned()]);
        assert_eq!(m.link, None);
        assert_eq!(m.notes, "keep me");
        assert_eq!(m.updated_at, Some(7_000));
        assert_eq!(fx, vec![Effect::SaveMeta(app.meta.clone())]);
        assert_eq!(toast_level(&app), Some(ToastLevel::Success));
    }

    #[test]
    fn meta_form_esc_discards() {
        let mut app = app_with(&["a"]);
        ch(&mut app, 'j');
        ch(&mut app, 'e');
        type_str(&mut app, "purpose");
        assert_empty(&press(&mut app, KeyCode::Esc));
        assert!(matches!(app.mode, Mode::Normal));
        assert!(app.meta.get(&lkey("a")).is_none());
    }

    #[test]
    fn meta_form_state_field_ignores_typing() {
        let mut app = app_with(&["a"]);
        ch(&mut app, 'j');
        ch(&mut app, 'e');
        press(&mut app, KeyCode::Tab);
        ch(&mut app, 'z');
        let Mode::EditMeta(form) = &app.mode else {
            panic!("meta form")
        };
        assert_eq!(form.state, WorkState::Active);
        assert_eq!(form.purpose.value(), "");
    }

    // ------------------------------------------------------------ new form

    fn new_form(app: &App) -> &NewForm {
        match &app.mode {
            Mode::NewWorktree(f) => f,
            other => panic!("expected new form, got {other:?}"),
        }
    }

    fn app_with_branches() -> App {
        let mut app = app_with(&["feat-login"]);
        app.handle_msg(Msg::Branches(Ok(vec![
            "feat-login".into(),
            "feat-search".into(),
            "main".into(),
            "fix-typo".into(),
            "release".into(),
        ])));
        app
    }

    #[test]
    fn new_form_prefill_and_suggestions() {
        let mut app = app_with_branches();
        ch(&mut app, 'n');
        let form = new_form(&app);
        assert_eq!(form.base.value(), "main");
        assert_eq!(form.focus, NewField::Branch);
        // Checked-out branches (main, feat-login) are excluded; recency order kept.
        assert_eq!(form.suggestions, vec!["feat-search", "fix-typo", "release"]);
        assert_eq!(form.suggestion, None);
        type_str(&mut app, "fs");
        assert_eq!(new_form(&app).suggestions, vec!["feat-search"]);
        type_str(&mut app, "zzz");
        assert_empty(&new_form(&app).suggestions);
    }

    #[test]
    fn new_form_suggestion_navigation_and_accept() {
        let mut app = app_with_branches();
        ch(&mut app, 'n');
        press(&mut app, KeyCode::Down);
        assert_eq!(new_form(&app).suggestion, Some(0));
        app.handle_key(ctrl('n'));
        assert_eq!(new_form(&app).suggestion, Some(1));
        app.handle_key(ctrl('p'));
        press(&mut app, KeyCode::Up);
        assert_eq!(new_form(&app).suggestion, None);
        // Up with no highlight moves focus.
        press(&mut app, KeyCode::Up);
        assert_eq!(new_form(&app).focus, NewField::Purpose);
        press(&mut app, KeyCode::Tab);
        assert_eq!(new_form(&app).focus, NewField::Branch);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Tab);
        let form = new_form(&app);
        assert_eq!(form.branch.value(), "fix-typo");
        assert_eq!(form.focus, NewField::Branch);
        assert_eq!(form.suggestion, None);
        press(&mut app, KeyCode::Tab);
        assert_eq!(new_form(&app).focus, NewField::Base);
        press(&mut app, KeyCode::Down);
        assert_eq!(new_form(&app).focus, NewField::Purpose);
        press(&mut app, KeyCode::BackTab);
        assert_eq!(new_form(&app).focus, NewField::Base);
    }

    #[test]
    fn new_form_esc_cancels() {
        let mut app = app_with_branches();
        ch(&mut app, 'n');
        type_str(&mut app, "x");
        assert_empty(&press(&mut app, KeyCode::Esc));
        assert!(matches!(app.mode, Mode::Normal));
        assert!(app.busy.is_none());
    }

    #[test]
    fn new_form_submit_validation_errors() {
        let mut app = app_with_branches();
        ch(&mut app, 'n');
        assert_empty(&press(&mut app, KeyCode::Enter));
        assert!(
            new_form(&app)
                .error
                .as_deref()
                .is_some_and(|e| e.contains("required"))
        );
        // Editing clears the error.
        type_str(&mut app, "a..b");
        assert_eq!(new_form(&app).error, None);
        assert_empty(&press(&mut app, KeyCode::Enter));
        assert!(
            new_form(&app)
                .error
                .as_deref()
                .is_some_and(|e| e.contains("invalid"))
        );
        app.handle_key(ctrl('u'));
        type_str(&mut app, "feat-login");
        assert_empty(&press(&mut app, KeyCode::Enter));
        assert!(
            new_form(&app)
                .error
                .as_deref()
                .is_some_and(|e| e.contains("checked out"))
        );
        assert!(app.busy.is_none());
    }

    #[test]
    fn new_form_submit_creates() {
        let mut app = app_with_branches();
        app.now = 9_000;
        ch(&mut app, 'n');
        type_str(&mut app, "feat/new");
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Tab);
        type_str(&mut app, "  Try things  ");
        let fx = press(&mut app, KeyCode::Enter);
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.busy.as_deref(), Some("Creating feat/new…"));
        let path = render_worktree_path(DEFAULT_WORKTREE_PATH, &ctx(), "feat/new");
        let meta = WorktreeMeta {
            purpose: "Try things".into(),
            state: WorkState::Active,
            created_at: Some(9_000),
            updated_at: Some(9_000),
            ..WorktreeMeta::default()
        };
        let req = NewWorktree {
            path,
            branch: "feat/new".into(),
            create_branch: true,
            base: Some("main".into()),
        };
        assert_eq!(fx, vec![Effect::Create { req, meta }]);
    }

    fn form_with(branch: &str, base: &str) -> NewForm {
        NewForm {
            branch: Input::new(branch.into()),
            base: Input::new(base.into()),
            ..NewForm::default()
        }
    }

    #[test]
    fn plan_new_rules() {
        let mut app = app_with_branches();
        // Existing branch: check it out, no base.
        let req = app.plan_new(&form_with(" fix-typo ", "develop")).unwrap();
        assert_eq!(req.branch, "fix-typo");
        assert!(!req.create_branch);
        assert_eq!(req.base, None);
        assert_eq!(
            req.path,
            render_worktree_path(DEFAULT_WORKTREE_PATH, &ctx(), "fix-typo")
        );
        assert_eq!(req.path, Path::new("/work/repo.worktrees/fix-typo"));
        // New branch: explicit base wins.
        let req = app.plan_new(&form_with("topic", "develop")).unwrap();
        assert!(req.create_branch);
        assert_eq!(req.base.as_deref(), Some("develop"));
        // Empty base → default base.
        let req = app.plan_new(&form_with("topic", "  ")).unwrap();
        assert_eq!(req.base.as_deref(), Some("main"));
        // Neither → HEAD.
        app.default_base = None;
        let req = app.plan_new(&form_with("topic", "")).unwrap();
        assert_eq!(req.base, None);
        assert!(req.create_branch);
        // Errors.
        assert!(app.plan_new(&form_with("   ", "")).is_err());
        assert!(app.plan_new(&form_with("bad name", "")).is_err());
        assert!(
            app.plan_new(&form_with("main", ""))
                .unwrap_err()
                .contains("checked out")
        );
        // `feat/login` renders to the same directory as the existing `feat-login`.
        let err = app.plan_new(&form_with("feat/login", "")).unwrap_err();
        assert!(err.contains("already a worktree"), "{err}");
    }

    #[test]
    fn created_selects_new_worktree_when_listed() {
        let mut app = app_with(&["a", "b"]);
        app.busy = Some("Creating x…".into());
        app.now = 4_000;
        let meta = WorktreeMeta {
            purpose: "p".into(),
            ..WorktreeMeta::default()
        };
        let fx = app.handle_msg(Msg::Created {
            result: Ok((lkey("new"), lpath("new"))),
            meta,
            branch: "new".into(),
        });
        assert!(app.busy.is_none());
        assert_eq!(app.meta_of(&lkey("new")).purpose, "p");
        assert_eq!(
            fx,
            vec![
                Effect::SaveMeta(app.meta.clone()),
                Effect::ListWorktrees,
                Effect::LoadBranches
            ]
        );
        assert!(app.loading);
        assert_eq!(toast_level(&app), Some(ToastLevel::Success));
        // A stale list without the new worktree keeps the selection pending.
        app.handle_msg(Msg::Worktrees(Ok(infos(&["a", "b"]))));
        assert_eq!(sel_name(&app).as_deref(), Some("main"));
        app.handle_msg(Msg::Worktrees(Ok(infos(&["a", "b", "new"]))));
        check(&app);
        assert_eq!(sel_name(&app).as_deref(), Some("new"));
        // Pending selection is consumed.
        select(&mut app, "a");
        app.handle_msg(Msg::Worktrees(Ok(infos(&["a", "b", "new"]))));
        assert_eq!(sel_name(&app).as_deref(), Some("a"));
    }

    #[test]
    fn created_error_clears_busy() {
        let mut app = app_with(&[]);
        app.busy = Some("Creating x…".into());
        let fx = app.handle_msg(Msg::Created {
            result: Err("exists".into()),
            meta: WorktreeMeta::default(),
            branch: "x".into(),
        });
        assert_empty(&fx);
        assert!(app.busy.is_none());
        assert_eq!(toast_level(&app), Some(ToastLevel::Error));
        assert!(toast_text(&app).contains("exists"));
    }

    #[test]
    fn branches_refresh_open_form_suggestions() {
        let mut app = app_with(&[]);
        ch(&mut app, 'n');
        assert_empty(&new_form(&app).suggestions);
        app.handle_msg(Msg::Branches(Ok(vec!["topic".into()])));
        assert_eq!(new_form(&app).suggestions, vec!["topic"]);
        app.handle_msg(Msg::Branches(Err("nope".into())));
        assert_eq!(toast_level(&app), Some(ToastLevel::Error));
        assert!(matches!(app.mode, Mode::NewWorktree(_)));
    }

    // --------------------------------------------------------------- paste

    #[test]
    fn paste_goes_to_focused_input() {
        let mut app = app_with(&["feat-login", "docs"]);
        app.branches = vec!["feat-x".into(), "other".into()];
        assert_empty(&app.handle_paste("ignored"));
        assert!(matches!(app.mode, Mode::Normal));

        ch(&mut app, '/');
        app.handle_paste("login\n");
        assert_eq!(app.filter.value(), "login ");
        assert_eq!(names(&app), vec!["feat-login"]);
        press(&mut app, KeyCode::Esc);

        ch(&mut app, 'n');
        app.handle_paste("feat");
        assert_eq!(new_form(&app).branch.value(), "feat");
        assert_eq!(new_form(&app).suggestions, vec!["feat-x"]);
        press(&mut app, KeyCode::Tab);
        app.handle_paste("-dev");
        assert_eq!(new_form(&app).base.value(), "main-dev");
        press(&mut app, KeyCode::Esc);

        ch(&mut app, 'e');
        app.handle_paste("why");
        press(&mut app, KeyCode::Tab);
        app.handle_paste("ignored on state field");
        let Mode::EditMeta(form) = &app.mode else {
            panic!("meta form")
        };
        assert_eq!(form.purpose.value(), "why");
    }

    // -------------------------------------------------------------- remove

    fn remove_kind(app: &App) -> (ConfirmKind, Option<String>) {
        match &app.mode {
            Mode::Confirm { kind, hint } => (kind.clone(), hint.clone()),
            other => panic!("expected confirm, got {other:?}"),
        }
    }

    #[test]
    fn remove_main_is_refused() {
        let mut app = app_with(&["a"]);
        ch(&mut app, 'd');
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(toast_level(&app), Some(ToastLevel::Error));
    }

    #[test]
    fn remove_clean_worktree() {
        let mut app = app_with(&["a"]);
        ch(&mut app, 'j');
        press(&mut app, KeyCode::Delete);
        let (kind, hint) = remove_kind(&app);
        assert_eq!(hint, None);
        assert_eq!(
            kind,
            ConfirmKind::Remove {
                key: lkey("a"),
                name: "a".into(),
                path: lpath("a"),
                branch: Some("a".into()),
                dirty: false,
                force: false,
                delete_branch: false,
            }
        );
        let fx = ch(&mut app, 'y');
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.busy.as_deref(), Some("Removing a…"));
        assert_eq!(
            fx,
            vec![Effect::Remove {
                key: lkey("a"),
                name: "a".into(),
                path: lpath("a"),
                force: false,
                delete_branch: None
            }]
        );
    }

    #[test]
    fn remove_dirty_requires_force_and_delete_branch_toggle() {
        let mut app = app_with(&["a"]);
        give_snapshot(&mut app, &linked("a"), snap(1, true));
        select(&mut app, "a");
        ch(&mut app, 'd');
        let (kind, _) = remove_kind(&app);
        assert!(matches!(kind, ConfirmKind::Remove { dirty: true, .. }));
        assert_empty(&press(&mut app, KeyCode::Enter));
        let (_, hint) = remove_kind(&app);
        assert_eq!(hint.as_deref(), Some(DIRTY_HINT));
        ch(&mut app, 'f');
        let (kind, hint) = remove_kind(&app);
        assert_eq!(hint, None);
        assert!(matches!(kind, ConfirmKind::Remove { force: true, .. }));
        ch(&mut app, 'b');
        ch(&mut app, 'b');
        ch(&mut app, 'b');
        assert!(matches!(
            remove_kind(&app).0,
            ConfirmKind::Remove {
                delete_branch: true,
                ..
            }
        ));
        ch(&mut app, 'x');
        assert!(matches!(app.mode, Mode::Confirm { .. }));
        let fx = press(&mut app, KeyCode::Enter);
        assert_eq!(
            fx,
            vec![Effect::Remove {
                key: lkey("a"),
                name: "a".into(),
                path: lpath("a"),
                force: true,
                delete_branch: Some("a".into()),
            }]
        );
    }

    #[test]
    fn remove_detached_cannot_delete_branch() {
        let mut app = new_app();
        let mut det = linked("det");
        det.branch = None;
        det.is_detached = true;
        app.handle_msg(Msg::Worktrees(Ok(vec![main_info(), det])));
        select(&mut app, "det");
        ch(&mut app, 'd');
        ch(&mut app, 'b');
        assert!(matches!(
            remove_kind(&app).0,
            ConfirmKind::Remove {
                delete_branch: false,
                branch: None,
                ..
            }
        ));
        let fx = ch(&mut app, 'y');
        assert!(matches!(
            &fx[..],
            [Effect::Remove {
                delete_branch: None,
                ..
            }]
        ));
    }

    #[test]
    fn remove_cancel() {
        for cancel in [KeyCode::Esc, KeyCode::Char('n')] {
            let mut app = app_with(&["a"]);
            ch(&mut app, 'j');
            ch(&mut app, 'd');
            assert_empty(&press(&mut app, cancel));
            assert!(matches!(app.mode, Mode::Normal));
            assert!(app.busy.is_none());
        }
    }

    #[test]
    fn removed_msg() {
        let mut app = app_with(&["a"]);
        set_meta(&mut app, &lkey("a"), |m| m.purpose = "x".into());
        app.busy = Some("Removing a…".into());
        let fx = app.handle_msg(Msg::Removed {
            key: lkey("a"),
            name: "a".into(),
            result: Ok(()),
        });
        assert!(app.busy.is_none());
        assert!(app.meta.get(&lkey("a")).is_none());
        assert_eq!(
            fx,
            vec![
                Effect::SaveMeta(app.meta.clone()),
                Effect::ListWorktrees,
                Effect::LoadBranches
            ]
        );
        assert_eq!(toast_level(&app), Some(ToastLevel::Success));

        let mut app = app_with(&["a"]);
        set_meta(&mut app, &lkey("a"), |m| m.purpose = "x".into());
        app.busy = Some("Removing a…".into());
        let fx = app.handle_msg(Msg::Removed {
            key: lkey("a"),
            name: "a".into(),
            result: Err("dirty".into()),
        });
        assert!(app.busy.is_none());
        assert!(app.meta.get(&lkey("a")).is_some());
        assert_eq!(fx, vec![Effect::ListWorktrees, Effect::LoadBranches]);
        assert_eq!(toast_level(&app), Some(ToastLevel::Error));
    }

    // --------------------------------------------------------------- prune

    #[test]
    fn prune_counts_orphans_and_drops_their_meta() {
        let mut app = new_app();
        let mut stale = linked("stale");
        stale.prunable = Some("gone".into());
        app.handle_msg(Msg::Worktrees(Ok(vec![main_info(), linked("live"), stale])));
        for k in [
            WorktreeKey::Main,
            lkey("live"),
            lkey("stale"),
            lkey("vanished"),
        ] {
            set_meta(&mut app, &k, |m| m.purpose = "p".into());
        }
        ch(&mut app, 'P');
        assert_eq!(remove_kind(&app).0, ConfirmKind::Prune { orphans: 2 });
        let fx = ch(&mut app, 'y');
        assert!(matches!(app.mode, Mode::Normal));
        assert!(app.meta.get(&WorktreeKey::Main).is_some());
        assert!(app.meta.get(&lkey("live")).is_some());
        assert!(app.meta.get(&lkey("stale")).is_none());
        assert!(app.meta.get(&lkey("vanished")).is_none());
        assert_eq!(fx, vec![Effect::Prune, Effect::SaveMeta(app.meta.clone())]);
        assert!(app.busy.is_some());
        let fx = app.handle_msg(Msg::OpResult {
            label: "prune".into(),
            result: Ok(()),
            refresh: true,
        });
        assert!(app.busy.is_none());
        assert_eq!(fx, vec![Effect::ListWorktrees]);
    }

    #[test]
    fn prune_cancel_and_unloaded_guard() {
        let mut app = new_app();
        set_meta(&mut app, &lkey("x"), |m| m.purpose = "p".into());
        ch(&mut app, 'P');
        assert!(
            matches!(app.mode, Mode::Normal),
            "no prune before the list loaded"
        );

        let mut app = app_with(&[]);
        set_meta(&mut app, &lkey("x"), |m| m.purpose = "p".into());
        ch(&mut app, 'P');
        assert_empty(&press(&mut app, KeyCode::Esc));
        assert!(app.meta.get(&lkey("x")).is_some());
    }

    // ------------------------------------------------ op results & ticks

    #[test]
    fn op_result_toasts_and_refreshes() {
        let mut app = app_with(&[]);
        app.busy = Some("x".into());
        let fx = app.handle_msg(Msg::OpResult {
            label: "lock".into(),
            result: Ok(()),
            refresh: true,
        });
        assert_eq!(fx, vec![Effect::ListWorktrees]);
        assert!(app.busy.is_none());
        assert_eq!(toast_level(&app), Some(ToastLevel::Success));

        let mut app = app_with(&[]);
        let fx = app.handle_msg(Msg::OpResult {
            label: "save metadata".into(),
            result: Err("disk".into()),
            refresh: false,
        });
        assert_empty(&fx);
        assert_eq!(toast_level(&app), Some(ToastLevel::Error));
        assert!(toast_text(&app).contains("disk"));

        let mut app = app_with(&[]);
        app.handle_msg(Msg::OpResult {
            label: "shell".into(),
            result: Ok(()),
            refresh: true,
        });
        assert!(app.toast.is_none());
    }

    #[test]
    fn tick_auto_refresh_rules() {
        let mut app = new_app();
        // Still loading the initial list.
        assert_empty(&app.handle_msg(Msg::Tick { now: 1_100 }));
        app.handle_msg(Msg::Worktrees(Ok(infos(&[]))));
        assert_empty(&app.handle_msg(Msg::Tick { now: 1_029 }));
        assert_eq!(app.now, 1_029);
        assert_eq!(
            app.handle_msg(Msg::Tick { now: 1_030 }),
            vec![Effect::ListWorktrees]
        );
        assert!(app.loading);
        assert_eq!(app.last_refresh, 1_030);
        assert_empty(&app.handle_msg(Msg::Tick { now: 1_100 }));
        app.handle_msg(Msg::Worktrees(Ok(infos(&[]))));
        app.busy = Some("Creating…".into());
        assert_empty(&app.handle_msg(Msg::Tick { now: 1_100 }));
        app.busy = None;
        app.config.refresh_interval_secs = 0;
        assert_empty(&app.handle_msg(Msg::Tick { now: 9_999 }));
        app.config.refresh_interval_secs = 30;
        assert_eq!(
            app.handle_msg(Msg::Tick { now: 9_999 }),
            vec![Effect::ListWorktrees]
        );
    }

    #[test]
    fn tick_counts_and_toasts_expire() {
        let mut app = app_with(&[]);
        app.info("hello");
        for i in 1..TOAST_TICKS {
            app.handle_msg(Msg::Tick { now: 1_000 });
            assert!(app.toast.is_some(), "tick {i}");
        }
        app.handle_msg(Msg::Tick { now: 1_000 });
        assert!(app.toast.is_none());
        assert_eq!(app.tick, TOAST_TICKS);

        app.error("bad");
        assert_eq!(
            app.toast.as_ref().unwrap().until_tick,
            app.tick + 3 * TOAST_TICKS
        );
        for _ in 0..2 * TOAST_TICKS {
            app.handle_msg(Msg::Tick { now: 1_000 });
        }
        assert!(app.toast.is_some());
        for _ in 0..TOAST_TICKS {
            app.handle_msg(Msg::Tick { now: 1_000 });
        }
        assert!(app.toast.is_none());
    }

    #[test]
    fn focus_gained_refreshes_when_idle() {
        let mut app = new_app();
        assert_empty(&app.handle_msg(Msg::FocusGained));
        app.handle_msg(Msg::Worktrees(Ok(infos(&[]))));
        assert_eq!(
            app.handle_msg(Msg::FocusGained),
            vec![Effect::ListWorktrees]
        );
    }

    // ------------------------------------------------------------ claude

    fn crun(state: RunState) -> ClaudeRun {
        ClaudeRun {
            prompt: "fix the tests".into(),
            started_at: 900,
            pid: Some(4242),
            resumed: None,
            state,
            exit_code: state.is_finished().then_some(0),
            finished_at: state.is_finished().then_some(990),
            session_id: Some("sess-1".into()),
            activity: Some("Edit src/a.rs".into()),
            result: state.is_finished().then(|| "All green.".to_owned()),
            turns: Some(3),
            cost_micros: Some(120_000),
            duration_ms: Some(90_000),
            permission_denials: 0,
        }
    }

    /// Feed a Claude read result for `key` at its current epoch.
    fn give_claude(app: &mut App, key: &WorktreeKey, run: Option<ClaudeRun>) {
        let epoch = app.claude_epoch(key);
        app.handle_msg(Msg::Claude {
            key: key.clone(),
            epoch,
            result: Ok(run),
        });
    }

    fn tick(app: &mut App) -> Vec<Effect> {
        let now = app.now + 1;
        app.handle_msg(Msg::Tick { now })
    }

    #[test]
    fn c_opens_prompt_form_and_enter_starts_run() {
        let mut app = app_with(&["a"]);
        give_claude(&mut app, &WorktreeKey::Main, None);
        give_claude(&mut app, &lkey("a"), None);
        select(&mut app, "a");
        assert_eq!(
            ch(&mut app, 'c'),
            vec![Effect::FindClaudeSession {
                key: lkey("a"),
                path: lpath("a"),
            }]
        );
        let Mode::ClaudePrompt(form) = &app.mode else {
            panic!("expected prompt form, got {:?}", app.mode)
        };
        assert_eq!(form.key, lkey("a"));
        assert_eq!(form.path, lpath("a"));
        assert_eq!(form.session, None);

        // Empty prompt is refused inline.
        assert_empty(&press(&mut app, KeyCode::Enter));
        let Mode::ClaudePrompt(form) = &app.mode else {
            panic!("form stays open")
        };
        assert!(form.error.is_some());

        type_str(&mut app, "make it fast");
        app.handle_paste(" and\nsafe");
        let fx = press(&mut app, KeyCode::Enter);
        assert_eq!(
            fx,
            vec![Effect::StartClaude {
                key: lkey("a"),
                path: lpath("a"),
                prompt: "make it fast and safe".into(),
                resume: None,
            }]
        );
        assert!(matches!(app.mode, Mode::Normal));
        assert!(app.claude_starting(&lkey("a")));
        assert_eq!(app.claude_active(), 1);

        // While starting: other Claude actions and reads wait.
        assert_empty(&ch(&mut app, 'c'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_empty(&ch(&mut app, 'x'));
        assert_empty(&ch(&mut app, 'C'));
        let fx = app.handle_msg(Msg::Worktrees(Ok(infos(&["a"]))));
        assert!(
            fx.contains(&Effect::LoadClaude(vec![(WorktreeKey::Main, 0)])),
            "only the main worktree is re-read: {fx:?}"
        );

        app.handle_msg(Msg::ClaudeStarted {
            key: lkey("a"),
            result: Ok(crun(RunState::Running)),
        });
        assert!(!app.claude_starting(&lkey("a")));
        assert!(app.claude_of(&lkey("a")).is_some_and(ClaudeRun::is_running));
        assert_eq!(app.claude_active(), 1);
        assert_eq!(toast_level(&app), Some(ToastLevel::Success));
    }

    #[test]
    fn prompt_form_session_toggle_resumes() {
        let mut app = app_with(&["a"]);
        select(&mut app, "a");
        give_claude(&mut app, &lkey("a"), Some(crun(RunState::Succeeded)));
        ch(&mut app, 'c');
        type_str(&mut app, "now add docs");
        press(&mut app, KeyCode::Tab);
        // Space toggles the session choice instead of typing.
        ch(&mut app, ' ');
        let Mode::ClaudePrompt(form) = &app.mode else {
            panic!("form open")
        };
        assert_eq!(form.focus, ClaudeField::Session);
        assert!(form.continue_session);
        assert_eq!(form.prompt.value(), "now add docs");
        let fx = press(&mut app, KeyCode::Enter);
        assert!(
            matches!(&fx[..], [Effect::StartClaude { resume: Some(Resume::Id(id)), .. }] if id == "sess-1"),
            "{fx:?}"
        );
    }

    #[test]
    fn prompt_form_offers_latest_session_once_found() {
        let mut app = app_with(&["a", "b"]);
        select(&mut app, "a");
        ch(&mut app, 'c');
        // Late or foreign answers change nothing.
        app.handle_msg(Msg::ClaudeSession {
            key: lkey("b"),
            found: true,
        });
        app.handle_msg(Msg::ClaudeSession {
            key: lkey("a"),
            found: false,
        });
        let Mode::ClaudePrompt(form) = &app.mode else {
            panic!("form open")
        };
        assert_eq!(form.session, None);

        app.handle_msg(Msg::ClaudeSession {
            key: lkey("a"),
            found: true,
        });
        type_str(&mut app, "carry on");
        press(&mut app, KeyCode::Tab);
        ch(&mut app, ' ');
        let fx = press(&mut app, KeyCode::Enter);
        assert!(
            matches!(
                &fx[..],
                [Effect::StartClaude {
                    resume: Some(Resume::Latest),
                    ..
                }]
            ),
            "{fx:?}"
        );
    }

    #[test]
    fn prompt_form_keeps_the_last_runs_session() {
        let mut app = app_with(&["a"]);
        select(&mut app, "a");
        give_claude(&mut app, &lkey("a"), Some(crun(RunState::Succeeded)));
        assert_empty(&ch(&mut app, 'c'));
        app.handle_msg(Msg::ClaudeSession {
            key: lkey("a"),
            found: true,
        });
        let Mode::ClaudePrompt(form) = &app.mode else {
            panic!("form open")
        };
        assert_eq!(form.session, Some(Resume::Id("sess-1".into())));
    }

    #[test]
    fn esc_cancels_prompt_form() {
        let mut app = app_with(&["a"]);
        ch(&mut app, 'c');
        type_str(&mut app, "x");
        assert_empty(&press(&mut app, KeyCode::Esc));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.claude_active(), 0);
    }

    #[test]
    fn running_run_blocks_new_prompt_and_x_confirms_stop() {
        let mut app = app_with(&["a"]);
        select(&mut app, "a");
        give_claude(&mut app, &lkey("a"), Some(crun(RunState::Running)));
        assert_empty(&ch(&mut app, 'c'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(toast_level(&app), Some(ToastLevel::Error));
        assert_empty(&ch(&mut app, 'C'));
        assert!(toast_text(&app).contains("still running"));

        assert_empty(&ch(&mut app, 'x'));
        assert!(matches!(
            app.mode,
            Mode::Confirm {
                kind: ConfirmKind::StopClaude { .. },
                ..
            }
        ));
        let fx = ch(&mut app, 'y');
        let [Effect::StopClaude { key, epoch }] = &fx[..] else {
            panic!("{fx:?}")
        };
        assert_eq!(key, &lkey("a"));
        // The stop result (current epoch) lands and notifies.
        app.handle_msg(Msg::Claude {
            key: lkey("a"),
            epoch: *epoch,
            result: Ok(Some(crun(RunState::Stopped))),
        });
        assert_eq!(
            app.claude_of(&lkey("a")).map(|r| r.state),
            Some(RunState::Stopped)
        );
        assert!(toast_text(&app).contains("stopped"), "{}", toast_text(&app));
    }

    #[test]
    fn x_dismisses_finished_run_and_reports_missing_run() {
        let mut app = app_with(&["a"]);
        select(&mut app, "a");
        assert_empty(&ch(&mut app, 'x'));
        assert!(toast_text(&app).contains("No Claude run"));

        give_claude(&mut app, &lkey("a"), Some(crun(RunState::Failed)));
        let fx = ch(&mut app, 'x');
        let [Effect::DismissClaude { key, epoch }] = &fx[..] else {
            panic!("{fx:?}")
        };
        assert_eq!((key, *epoch), (&lkey("a"), 1));
        assert!(app.claude_of(&lkey("a")).is_none());
    }

    #[test]
    fn stale_reads_are_ignored() {
        let mut app = app_with(&["a"]);
        give_claude(&mut app, &lkey("a"), Some(crun(RunState::Succeeded)));
        select(&mut app, "a");
        // Dismiss bumps the epoch; a read requested before must not
        // resurrect the run.
        ch(&mut app, 'x');
        app.handle_msg(Msg::Claude {
            key: lkey("a"),
            epoch: 0,
            result: Ok(Some(crun(RunState::Succeeded))),
        });
        assert!(app.claude_of(&lkey("a")).is_none());
    }

    #[test]
    fn tick_polls_only_running_runs_without_duplicates() {
        let mut app = app_with(&["a", "b"]);
        // Clear the reads requested by the initial listing.
        for key in [WorktreeKey::Main, lkey("a"), lkey("b")] {
            give_claude(&mut app, &key, None);
        }
        give_claude(&mut app, &lkey("a"), Some(crun(RunState::Running)));
        give_claude(&mut app, &lkey("b"), Some(crun(RunState::Succeeded)));
        let mut polls = Vec::new();
        for _ in 0..CLAUDE_POLL_TICKS * 2 {
            polls.extend(
                tick(&mut app)
                    .into_iter()
                    .filter(|e| matches!(e, Effect::LoadClaude(_))),
            );
        }
        // The first poll is still in flight at the second poll time.
        assert_eq!(polls, vec![Effect::LoadClaude(vec![(lkey("a"), 0)])]);
        give_claude(&mut app, &lkey("a"), Some(crun(RunState::Running)));
        let mut again = Vec::new();
        for _ in 0..CLAUDE_POLL_TICKS {
            again.extend(tick(&mut app));
        }
        assert!(again.contains(&Effect::LoadClaude(vec![(lkey("a"), 0)])));
    }

    #[test]
    fn finishing_run_raises_toast_by_outcome() {
        for (state, level, needle) in [
            (RunState::Succeeded, ToastLevel::Success, "finished"),
            (RunState::Failed, ToastLevel::Error, "All green."),
            (RunState::Interrupted, ToastLevel::Error, "interrupted"),
        ] {
            let mut app = app_with(&["a"]);
            give_claude(&mut app, &lkey("a"), Some(crun(RunState::Running)));
            app.toast = None;
            give_claude(&mut app, &lkey("a"), Some(crun(state)));
            assert_eq!(toast_level(&app), Some(level), "{state:?}");
            assert!(toast_text(&app).contains(needle), "{}", toast_text(&app));
        }
        // Finishing re-reads the worktree's git status.
        let mut app = app_with(&["a"]);
        give_claude(&mut app, &lkey("a"), Some(crun(RunState::Running)));
        let epoch = app.claude_epoch(&lkey("a"));
        let fx = app.handle_msg(Msg::Claude {
            key: lkey("a"),
            epoch,
            result: Ok(Some(crun(RunState::Succeeded))),
        });
        assert_eq!(
            fx,
            vec![Effect::LoadSnapshots(vec![(lkey("a"), lpath("a"))])]
        );
        // A run that was already finished when first seen stays quiet.
        let mut app = app_with(&["a"]);
        app.toast = None;
        give_claude(&mut app, &lkey("a"), Some(crun(RunState::Succeeded)));
        assert_eq!(app.toast, None);
    }

    #[test]
    fn claude_errors_do_not_clear_busy() {
        let mut app = app_with(&["a"]);
        app.busy = Some("Creating x…".into());
        app.handle_msg(Msg::Claude {
            key: lkey("a"),
            epoch: 0,
            result: Err("bad record".into()),
        });
        assert_eq!(app.busy.as_deref(), Some("Creating x…"));
        assert_eq!(toast_level(&app), Some(ToastLevel::Error));
    }

    #[test]
    fn failed_start_toasts_and_resyncs() {
        let mut app = app_with(&["a"]);
        give_claude(&mut app, &lkey("a"), None);
        select(&mut app, "a");
        ch(&mut app, 'c');
        type_str(&mut app, "p");
        press(&mut app, KeyCode::Enter);
        let fx = app.handle_msg(Msg::ClaudeStarted {
            key: lkey("a"),
            result: Err("no sh".into()),
        });
        assert!(!app.claude_starting(&lkey("a")));
        assert_eq!(fx, vec![Effect::LoadClaude(vec![(lkey("a"), 1)])]);
        assert!(toast_text(&app).contains("no sh"));
    }

    #[test]
    fn exited_message_triggers_read() {
        let mut app = app_with(&["a"]);
        give_claude(&mut app, &lkey("a"), Some(crun(RunState::Running)));
        let fx = app.handle_msg(Msg::ClaudeExited { key: lkey("a") });
        assert_eq!(fx, vec![Effect::LoadClaude(vec![(lkey("a"), 0)])]);
    }

    #[test]
    fn big_c_opens_interactive_claude_resuming_session() {
        let mut app = app_with(&["a"]);
        select(&mut app, "a");
        assert_eq!(
            ch(&mut app, 'C'),
            vec![Effect::OpenClaude {
                path: lpath("a"),
                session: None
            }]
        );
        give_claude(&mut app, &lkey("a"), Some(crun(RunState::Succeeded)));
        assert_eq!(
            ch(&mut app, 'C'),
            vec![Effect::OpenClaude {
                path: lpath("a"),
                session: Some("sess-1".into())
            }]
        );
        // Returning from it is silent and refreshes.
        app.toast = None;
        let fx = app.handle_msg(Msg::OpResult {
            label: "claude".into(),
            result: Ok(()),
            refresh: true,
        });
        assert_eq!(app.toast, None);
        assert!(fx.contains(&Effect::ListWorktrees));
    }

    #[test]
    fn claude_refused_in_prunable_worktree() {
        let mut app = new_app();
        let mut gone = linked("gone");
        gone.prunable = Some("missing".into());
        app.handle_msg(Msg::Worktrees(Ok(vec![main_info(), gone])));
        select(&mut app, "gone");
        assert_empty(&ch(&mut app, 'c'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(toast_level(&app), Some(ToastLevel::Error));
    }

    #[test]
    fn relist_and_removal_drop_runs_of_vanished_worktrees() {
        let mut app = app_with(&["a", "b"]);
        give_claude(&mut app, &lkey("a"), Some(crun(RunState::Succeeded)));
        give_claude(&mut app, &lkey("b"), Some(crun(RunState::Succeeded)));
        app.handle_msg(Msg::Removed {
            key: lkey("a"),
            name: "a".into(),
            result: Ok(()),
        });
        assert!(app.claude_of(&lkey("a")).is_none());
        app.handle_msg(Msg::Worktrees(Ok(infos(&[]))));
        assert!(app.claude_of(&lkey("b")).is_none());
    }

    // ------------------------------------------------- review / merge / PRs

    fn finished(state: RunState, at: i64) -> ClaudeRun {
        ClaudeRun {
            finished_at: Some(at),
            ..crun(state)
        }
    }

    fn view_key(app: &App) -> Option<WorktreeKey> {
        match &app.mode {
            Mode::Review(v) => Some(v.key.clone()),
            _ => None,
        }
    }

    fn pr(branch: &str, state: crate::github::PrState) -> crate::github::PullRequest {
        crate::github::PullRequest {
            number: 7,
            title: "Do the thing".into(),
            url: "https://github.com/o/r/pull/7".into(),
            state,
            review: None,
            checks: crate::github::Checks::Passing,
            branch: branch.into(),
            head_oid: "a".repeat(40),
        }
    }

    /// main + a + b; a finished at 990, b failed earlier at 980, main runs.
    fn review_app() -> App {
        let mut app = app_with(&["a", "b"]);
        give_claude(
            &mut app,
            &lkey("a"),
            Some(finished(RunState::Succeeded, 990)),
        );
        give_claude(&mut app, &lkey("b"), Some(finished(RunState::Failed, 980)));
        give_claude(&mut app, &WorktreeKey::Main, Some(crun(RunState::Running)));
        for info in infos(&["a", "b"]) {
            give_snapshot(&mut app, &info, snap(900, false));
        }
        app
    }

    /// `R`, then the review diff fixture arrives. Its rows: `Cargo.lock`,
    /// `logo.png`, `src/auth.rs`, `refresh`, `normalize` (cosmetic),
    /// `src/token_cache.rs`, `TokenCache`.
    fn loaded_review() -> App {
        let mut app = review_app();
        ch(&mut app, 'R');
        feed_diff(&mut app, crate::ui::test_support::review_diff());
        app
    }

    fn feed_diff(app: &mut App, diff: crate::review::ReviewDiff) {
        let (key, path) = match &app.mode {
            Mode::Review(view) => (view.key.clone(), view.path.clone()),
            _ => panic!("not reviewing"),
        };
        app.handle_msg(Msg::Diff {
            key,
            path,
            result: Ok(diff),
        });
    }

    fn review(app: &App) -> &crate::app::ReviewView {
        match &app.mode {
            Mode::Review(view) => view,
            other => panic!("not reviewing: {other:?}"),
        }
    }

    #[test]
    fn braces_select_non_cosmetic_entities() {
        let mut app = loaded_review();
        for expected in [3, 6, 6] {
            ch(&mut app, '}');
            assert_eq!(review(&app).selected, Some(expected));
        }
        for expected in [3, 3] {
            ch(&mut app, '{');
            assert_eq!(review(&app).selected, Some(expected));
        }
    }

    #[test]
    fn selecting_narrows_the_diff_and_esc_clears_then_closes() {
        let mut app = loaded_review();
        let diff = crate::ui::test_support::review_diff();
        let rows = diff.semantic.rows();
        ch(&mut app, ' ');
        ch(&mut app, 'j');
        let view = review(&app);
        assert_eq!(view.selected, Some(0));
        assert_eq!(view.excerpt, Some(crate::review::excerpt(&diff, rows[0])));
        assert_eq!(view.scroll, 0);
        ch(&mut app, 'k');
        assert_eq!(review(&app).selected, Some(0), "clamped at the first row");
        press(&mut app, KeyCode::Esc);
        assert_eq!(review(&app).selected, None);
        assert_eq!(review(&app).excerpt, None);
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn scroll_keys_move_the_diff_pane_and_clamp() {
        let mut app = loaded_review();
        let max = app.review_max_scroll(review(&app));
        assert_eq!(max, crate::ui::test_support::review_diff().patch.len() + 1);
        ch(&mut app, ' ');
        assert_eq!(review(&app).scroll, REVIEW_PAGE.min(max));
        ch(&mut app, 'g');
        assert_eq!(review(&app).scroll, 0);
        ch(&mut app, 'G');
        assert_eq!(review(&app).scroll, max);
        ch(&mut app, '}');
        let view = review(&app);
        assert_eq!(view.scroll, 0, "a new selection starts at its top");
        let lines = view.excerpt.as_ref().map(|e| e.lines).unwrap();
        assert_eq!(app.review_max_scroll(view), lines + 1);
    }

    #[test]
    fn reload_keeps_the_selection_when_the_row_is_still_there() {
        let mut app = loaded_review();
        ch(&mut app, '}');
        ch(&mut app, 'r');
        feed_diff(&mut app, crate::ui::test_support::review_diff());
        assert_eq!(review(&app).selected, Some(3));
        assert!(review(&app).excerpt.is_some());

        ch(&mut app, 'G');
        ch(&mut app, '}');
        ch(&mut app, '}');
        assert_eq!(review(&app).selected, Some(6));
        ch(&mut app, 'r');
        let mut gone = crate::ui::test_support::review_diff();
        gone.semantic.entities.retain(|e| e.name != "TokenCache");
        feed_diff(&mut app, gone);
        assert_eq!(review(&app).selected, None);
        assert_eq!(review(&app).excerpt, None);
    }

    #[test]
    fn selecting_an_entity_far_down_its_hunk_scrolls_to_it() {
        let mut app = review_app();
        ch(&mut app, 'R');
        let mut diff = crate::ui::test_support::review_diff();
        let added = (1..=30)
            .map(|i| format!("+line {i}\n"))
            .collect::<Vec<_>>()
            .concat();
        let parsed = crate::review::parse_patch(&format!(
            "diff --git a/src/auth.rs b/src/auth.rs\n--- a/src/auth.rs\n+++ b/src/auth.rs\n@@ -0,0 +1,30 @@\n{added}"
        ));
        diff.patch = parsed.patch;
        diff.sections = parsed.sections;
        diff.semantic.entities[0].lines = Some((20, 22));
        feed_diff(&mut app, diff);
        ch(&mut app, '}');
        let view = review(&app);
        assert_eq!(view.selected, Some(3));
        // `+line 20` is excerpt line 23; three lines of context stay above it.
        assert_eq!(view.scroll, 20);
        ch(&mut app, 'j');
        assert_eq!(
            review(&app).scroll,
            0,
            "an entity near the top starts there"
        );
    }

    #[test]
    fn mouse_selects_and_scrolls_in_the_review() {
        let mut app = loaded_review();
        app.handle_mouse(ReviewMouse::Select(2));
        assert_eq!(review(&app).selected, Some(2));
        assert!(review(&app).excerpt.is_some());
        app.handle_mouse(ReviewMouse::Select(99));
        assert_eq!(review(&app).selected, Some(2), "out of range is ignored");
        app.handle_mouse(ReviewMouse::ScrollDiffTo(3));
        assert_eq!(review(&app).scroll, 3);
        app.handle_mouse(ReviewMouse::ScrollDiffTo(10_000));
        assert_eq!(review(&app).scroll, app.review_max_scroll(review(&app)));
    }

    #[test]
    fn mouse_is_wanted_only_in_the_review_view() {
        let mut app = review_app();
        assert!(!app.wants_mouse());
        assert_empty(&app.handle_mouse(ReviewMouse::Select(0)));
        select(&mut app, "a");
        ch(&mut app, 'R');
        assert!(app.wants_mouse());
        ch(&mut app, 'd');
        assert!(matches!(app.mode, Mode::Confirm { .. }));
        assert!(
            !app.wants_mouse(),
            "dialogs over the review are keyboard-only"
        );
        press(&mut app, KeyCode::Esc);
        assert!(app.wants_mouse());
        ch(&mut app, 'c');
        assert!(matches!(app.mode, Mode::ClaudePrompt(_)));
        assert!(!app.wants_mouse());
    }

    #[test]
    fn moving_through_the_queue_resets_the_selection() {
        let mut app = loaded_review();
        ch(&mut app, '}');
        ch(&mut app, 'n');
        assert_eq!(review(&app).selected, None);
        assert_eq!(review(&app).excerpt, None);
    }

    #[test]
    fn review_queue_is_finished_runs_oldest_first() {
        let mut app = review_app();
        assert_eq!(app.review_queue(), vec![lkey("b"), lkey("a")]);
        select(&mut app, "main");
        ch(&mut app, 'R');
        assert_eq!(
            view_key(&app),
            Some(WorktreeKey::Main),
            "R opens any worktree"
        );
        let fx = ch(&mut app, 'n');
        assert_eq!(
            fx,
            vec![Effect::LoadDiff {
                key: lkey("b"),
                path: lpath("b"),
                base: Some("main".into()),
            }],
            "n from an unqueued worktree goes to the front"
        );
        assert_eq!(view_key(&app), Some(lkey("b")));
        assert_eq!(
            sel_name(&app).as_deref(),
            Some("b"),
            "list follows the review"
        );

        app.handle_msg(Msg::Diff {
            key: lkey("b"),
            path: lpath("b"),
            result: Ok(crate::review::parse_patch("diff --git a/x b/x\n+1\n")),
        });
        let Mode::Review(view) = &app.mode else {
            panic!()
        };
        assert!(matches!(view.diff, Load::Ready(_)));
        // A stale diff for another worktree is ignored.
        app.handle_msg(Msg::Diff {
            key: lkey("a"),
            path: lpath("a"),
            result: Err("x".into()),
        });
        let Mode::Review(view) = &app.mode else {
            panic!()
        };
        assert!(matches!(view.diff, Load::Ready(_)));

        ch(&mut app, ' ');
        let Mode::Review(view) = &app.mode else {
            panic!()
        };
        assert_eq!(view.scroll, REVIEW_PAGE.min(app.review_max_scroll(view)));
        assert!(view.scroll > 0);
        ch(&mut app, 'n');
        assert_eq!(view_key(&app), Some(lkey("a")));
        ch(&mut app, 'n');
        assert_eq!(view_key(&app), Some(lkey("b")), "wraps");
        ch(&mut app, 'p');
        assert_eq!(view_key(&app), Some(lkey("a")));
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn review_opens_at_the_selected_worktree_or_says_it_is_empty() {
        let mut app = review_app();
        select(&mut app, "a");
        ch(&mut app, 'R');
        assert_eq!(view_key(&app), Some(lkey("a")));

        let mut app = app_with(&["a"]);
        select(&mut app, "a");
        ch(&mut app, 'R');
        assert_eq!(view_key(&app), Some(lkey("a")), "with or without a run");

        app.mode = Mode::Normal;
        app.view.clear();
        app.selected = 0;
        assert_empty(&ch(&mut app, 'R'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(toast_level(&app), Some(ToastLevel::Info));
    }

    #[test]
    fn review_queue_adds_worktrees_with_changes_after_runs() {
        let mut app = review_app();
        give_snapshot(&mut app, &main_info(), snap(900, true));
        assert_eq!(
            app.review_queue(),
            vec![lkey("b"), lkey("a")],
            "Claude still works in main"
        );
        give_claude(&mut app, &WorktreeKey::Main, None);
        assert_eq!(
            app.review_queue(),
            vec![lkey("b"), lkey("a"), WorktreeKey::Main]
        );

        let mut app = app_with(&["a", "b"]);
        let mut ahead = snap(900, false);
        ahead.ahead_of_base = Some(2);
        give_snapshot(&mut app, &linked("b"), ahead);
        give_snapshot(&mut app, &linked("a"), snap(900, false));
        assert_eq!(app.review_queue(), vec![lkey("b")], "clean a is left out");

        // Without a run there is nothing to dismiss; the entry stays.
        select(&mut app, "b");
        ch(&mut app, 'R');
        assert_empty(&ch(&mut app, 'x'));
        assert_eq!(view_key(&app), Some(lkey("b")));
        assert_eq!(toast_level(&app), Some(ToastLevel::Info));
    }

    #[test]
    fn review_of_a_busy_worktree_neither_dismisses_nor_follows_up() {
        let mut app = review_app();
        select(&mut app, "main");
        ch(&mut app, 'R');
        assert_empty(&ch(&mut app, 'x'));
        assert_empty(&ch(&mut app, 'c'));
        assert_eq!(view_key(&app), Some(WorktreeKey::Main));
        assert!(
            app.claude_of(&WorktreeKey::Main)
                .is_some_and(ClaudeRun::is_running)
        );
    }

    #[test]
    fn dismissing_in_review_moves_on_until_empty() {
        let mut app = review_app();
        select(&mut app, "b");
        ch(&mut app, 'R');
        let fx = ch(&mut app, 'x');
        assert!(
            fx.iter()
                .any(|e| matches!(e, Effect::DismissClaude { key, .. } if *key == lkey("b")))
        );
        assert!(
            fx.iter()
                .any(|e| matches!(e, Effect::LoadDiff { key, .. } if *key == lkey("a")))
        );
        assert_eq!(view_key(&app), Some(lkey("a")));
        ch(&mut app, 'x');
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(toast_level(&app), Some(ToastLevel::Success));
        assert_eq!(app.review_queue(), Vec::<WorktreeKey>::new());
    }

    #[test]
    fn accept_without_remote_merges_into_the_base_worktree() {
        let mut app = review_app();
        let mut dirty = snap(900, true);
        dirty.status.files.push(crate::git::FileChange {
            path: "src/x.rs".into(),
            orig_path: None,
            index: '.',
            worktree: 'M',
        });
        give_snapshot(&mut app, &linked("a"), dirty);
        // A merge into a worktree where Claude works is refused.
        give_claude(&mut app, &WorktreeKey::Main, None);
        select(&mut app, "a");
        ch(&mut app, 'R');
        assert_empty(&ch(&mut app, 'a'));
        let Mode::MergeInto(form) = &app.mode else {
            panic!("{:?}", app.mode)
        };
        assert_eq!(form.source_branch, "a");
        let names: Vec<&str> = form.targets.iter().map(|t| t.branch.as_str()).collect();
        assert_eq!(names, ["main", "b"]);
        assert_eq!(form.targets[form.selected].branch, "main", "base branch");
        assert_eq!(form.changes, 1);
        assert_eq!(
            form.subject, "fix the tests",
            "prompt when there is no purpose"
        );

        ch(&mut app, 's');
        let Mode::MergeInto(form) = &app.mode else {
            panic!()
        };
        assert_eq!(form.style, crate::merge::MergeStyle::Ff);
        ch(&mut app, 's');
        ch(&mut app, 's');
        let fx = press(&mut app, KeyCode::Enter);
        let [Effect::Merge { key, target, req }] = fx.as_slice() else {
            panic!("{fx:?}")
        };
        assert_eq!((key, target), (&lkey("a"), &WorktreeKey::Main));
        assert_eq!(req.target_branch, "main");
        assert_eq!(req.style, crate::merge::MergeStyle::Merge);
        assert_eq!(req.commit_first.as_deref(), Some("fix the tests"));
        assert_eq!(req.message, "Merge a: fix the tests");
        assert!(app.busy.is_some());

        let fx = app.handle_msg(Msg::Merged {
            key: lkey("a"),
            target: WorktreeKey::Main,
            target_branch: "main".into(),
            result: Ok(crate::merge::MergeOutcome {
                branch: "a".into(),
                committed: true,
                merged_head: "a".repeat(40),
                commits: 2,
                notes: Vec::new(),
            }),
        });
        assert!(app.busy.is_none());
        let meta = app.meta_of(&lkey("a"));
        assert_eq!(meta.state, WorkState::Done);
        assert_eq!(meta.merged.as_ref().unwrap().into, "main");
        assert!(fx.iter().any(|e| matches!(e, Effect::SaveMeta(_))));
        assert!(
            fx.iter()
                .any(|e| matches!(e, Effect::DismissClaude { key, .. } if *key == lkey("a")))
        );
        assert_eq!(
            view_key(&app),
            Some(lkey("b")),
            "back to the queue, next entry"
        );
    }

    #[test]
    fn failed_merge_returns_to_the_same_review_entry() {
        let mut app = review_app();
        give_claude(&mut app, &WorktreeKey::Main, None);
        select(&mut app, "a");
        ch(&mut app, 'R');
        ch(&mut app, 'm');
        assert!(matches!(
            press(&mut app, KeyCode::Enter).as_slice(),
            [Effect::Merge { .. }]
        ));
        app.handle_msg(Msg::Merged {
            key: lkey("a"),
            target: WorktreeKey::Main,
            target_branch: "main".into(),
            result: Err("merge conflicts in x".into()),
        });
        assert_eq!(toast_level(&app), Some(ToastLevel::Error));
        assert_eq!(view_key(&app), Some(lkey("a")));
        assert!(app.meta_of(&lkey("a")).merged.is_none());
    }

    #[test]
    fn merge_dialog_refuses_dirty_target_and_cancels_back_to_review() {
        let mut app = review_app();
        give_snapshot(&mut app, &main_info(), snap(900, true));
        select(&mut app, "a");
        ch(&mut app, 'm');
        assert_empty(&press(&mut app, KeyCode::Enter));
        let Mode::MergeInto(form) = &app.mode else {
            panic!()
        };
        assert!(form.error.as_deref().unwrap().contains("uncommitted"));
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Normal), "opened from the list");

        ch(&mut app, 'R');
        let at = view_key(&app);
        ch(&mut app, 'm');
        press(&mut app, KeyCode::Esc);
        assert_eq!(view_key(&app), at, "opened from review");
    }

    #[test]
    fn merge_refused_for_detached_or_busy_worktrees() {
        let mut app = review_app();
        select(&mut app, "main");
        assert_empty(&ch(&mut app, 'm'));
        assert!(matches!(app.mode, Mode::Normal), "Claude runs in main");
        assert_eq!(toast_level(&app), Some(ToastLevel::Error));
    }

    #[test]
    fn accept_with_remote_publishes_a_pr() {
        let mut app = review_app();
        app.has_remote = true;
        select(&mut app, "a");
        ch(&mut app, 'R');
        ch(&mut app, 'a');
        let Mode::Confirm {
            kind: ConfirmKind::Publish { req, existing, .. },
            ..
        } = &app.mode
        else {
            panic!("{:?}", app.mode)
        };
        assert_eq!(req.branch, "a");
        assert_eq!(req.base.as_deref(), Some("main"));
        assert_eq!(req.title, "fix the tests");
        assert!(req.body.contains("All green."));
        assert_eq!(*existing, None);
        let fx = ch(&mut app, 'y');
        assert!(matches!(fx.as_slice(), [Effect::Publish { key, .. }] if *key == lkey("a")));

        let fx = app.handle_msg(Msg::Published {
            key: lkey("a"),
            result: Ok(crate::review::PublishOutcome {
                committed: false,
                remote: "origin".into(),
                pr_url: "https://github.com/o/r/pull/9".into(),
                created: true,
                notes: Vec::new(),
            }),
        });
        let meta = app.meta_of(&lkey("a"));
        assert_eq!(meta.link.as_deref(), Some("https://github.com/o/r/pull/9"));
        assert_eq!(meta.state, WorkState::Review);
        assert!(fx.contains(&Effect::LoadPrs));
        assert_eq!(view_key(&app), Some(lkey("b")));
    }

    #[test]
    fn follow_up_from_review_continues_the_session() {
        let mut app = review_app();
        select(&mut app, "a");
        ch(&mut app, 'R');
        ch(&mut app, 'c');
        let Mode::ClaudePrompt(form) = &app.mode else {
            panic!()
        };
        assert!(form.continue_session);
        assert_eq!(app.review_origin, Some(lkey("a")));
        press(&mut app, KeyCode::Esc);
        assert_eq!(view_key(&app), Some(lkey("a")), "esc returns to review");

        ch(&mut app, 'c');
        type_str(&mut app, "also add docs");
        let fx = press(&mut app, KeyCode::Enter);
        assert!(fx.iter().any(|e| matches!(
            e,
            Effect::StartClaude { resume: Some(Resume::Id(s)), .. } if s == "sess-1"
        )));
        assert_eq!(
            view_key(&app),
            Some(lkey("b")),
            "a left the queue while it runs"
        );
    }

    #[test]
    fn prs_load_on_startup_poll_and_stop_when_unavailable() {
        let mut app = new_app();
        assert!(
            !app.startup_effects().contains(&Effect::LoadPrs),
            "no remote"
        );
        assert!(app.github.disabled.is_some());

        let mut app = new_app();
        app.has_remote = true;
        assert!(app.startup_effects().contains(&Effect::LoadPrs));
        assert_eq!(app.load_prs(false), None, "one in flight");
        app.handle_msg(Msg::Prs(Err(crate::github::PrError {
            message: "gh auth login".into(),
            permanent: true,
        })));
        assert!(app.github.disabled.is_some());
        app.now += 10_000;
        assert!(
            !tick(&mut app).contains(&Effect::LoadPrs),
            "off after a permanent error"
        );
        let fx = ch(&mut app, 'r');
        assert!(fx.contains(&Effect::LoadPrs), "manual refresh retries");

        app.handle_msg(Msg::Prs(Ok(vec![pr("a", crate::github::PrState::Open)])));
        assert!(app.github.disabled.is_none() && app.github.loaded);
        app.now += 10_000;
        assert!(tick(&mut app).contains(&Effect::LoadPrs), "polled again");
        app.handle_msg(Msg::Prs(Err(crate::github::PrError {
            message: "network".into(),
            permanent: false,
        })));
        assert_eq!(app.github.prs.len(), 1, "transient errors keep the data");
        assert_eq!(app.github.error.as_deref(), Some("network"));
    }

    #[test]
    fn pr_suggested_state_and_link_fallback() {
        let mut app = app_with(&["a"]);
        app.has_remote = true;
        select(&mut app, "a");
        ch(&mut app, 'a');
        assert_eq!(toast_level(&app), Some(ToastLevel::Info), "no PR yet");

        app.handle_msg(Msg::Prs(Ok(vec![pr("a", crate::github::PrState::Merged)])));
        let wt = app.selected().unwrap().clone();
        assert_eq!(app.pr_of(&wt).map(|p| p.number), Some(7));
        assert_eq!(
            ch(&mut app, 'u'),
            vec![Effect::OpenUrl("https://github.com/o/r/pull/7".into())]
        );
        let fx = ch(&mut app, 'a');
        assert!(matches!(fx.as_slice(), [Effect::SaveMeta(_)]));
        assert_eq!(app.meta_of(&lkey("a")).state, WorkState::Done);
        assert_empty(&ch(&mut app, 'a'));
    }

    #[test]
    fn clean_merged_confirms_safe_targets_and_lists_the_rest() {
        let mut app = app_with(&["a", "b", "c"]);
        for info in infos(&["a", "b", "c"]) {
            give_snapshot(&mut app, &info, snap(900, false));
        }
        let record = |head: &str| crate::meta::MergeRecord {
            into: "main".into(),
            head: head.into(),
            at: 1,
            ..crate::meta::MergeRecord::default()
        };
        set_meta(&mut app, &lkey("a"), |m| {
            m.merged = Some(record(&"a".repeat(40)));
        });
        set_meta(&mut app, &lkey("b"), |m| m.merged = Some(record("old")));
        ch(&mut app, 'M');
        let Mode::Confirm {
            kind: ConfirmKind::CleanMerged { targets, skipped },
            ..
        } = &app.mode
        else {
            panic!("{:?}", app.mode)
        };
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].key, lkey("a"));
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].0, "b");
        let fx = ch(&mut app, 'y');
        assert!(matches!(fx.as_slice(), [Effect::CleanMerged(t)] if t.len() == 1));
        assert!(app.busy.is_some());

        let fx = app.handle_msg(Msg::Cleaned {
            removed: vec![lkey("a")],
            failed: vec![],
        });
        assert!(app.busy.is_none());
        assert!(app.meta.get(&lkey("a")).is_none());
        assert!(fx.iter().any(|e| matches!(e, Effect::SaveMeta(_))));
        assert!(fx.contains(&Effect::ListWorktrees));
        assert_eq!(toast_level(&app), Some(ToastLevel::Success));
    }

    #[test]
    fn clean_merged_with_nothing_to_do_just_says_so() {
        let mut app = app_with(&["a"]);
        assert_empty(&ch(&mut app, 'M'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(toast_level(&app), Some(ToastLevel::Info));
    }

    // ------------------------------------------------------- git actions

    /// `feat` (selected) next to the main worktree, with branches to switch to.
    fn git_app() -> App {
        let mut app = app_with(&["feat"]);
        app.handle_msg(Msg::Branches(Ok(vec![
            "feat".into(),
            "topic".into(),
            "main".into(),
            "fix".into(),
        ])));
        select(&mut app, "feat");
        app
    }

    fn switch_form(app: &App) -> &SwitchForm {
        match &app.mode {
            Mode::SwitchBranch(f) => f,
            other => panic!("not switching: {other:?}"),
        }
    }

    fn set_switch_input(app: &mut App, text: &str) {
        let Mode::SwitchBranch(form) = &mut app.mode else {
            panic!("not switching");
        };
        form.branch = Input::from(text);
        form.suggestion = None;
    }

    fn feat_status(app: &mut App, status: StatusSummary) {
        give_snapshot(
            app,
            &linked("feat"),
            GitSnapshot {
                status,
                ..GitSnapshot::default()
            },
        );
    }

    #[test]
    fn switch_form_suggests_and_switches_to_a_branch() {
        let mut app = git_app();
        ch(&mut app, 'b');
        let form = switch_form(&app);
        assert_eq!(
            form.suggestions,
            ["topic", "fix"],
            "checked-out branches excluded"
        );
        assert_eq!(form.current.as_deref(), Some("feat"));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        assert_eq!(switch_form(&app).choice(), "fix");

        let fx = press(&mut app, KeyCode::Enter);
        assert_eq!(
            fx,
            [Effect::Sync {
                key: lkey("feat"),
                path: lpath("feat"),
                op: SyncOp::Switch {
                    branch: "fix".into()
                },
            }]
        );
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.busy.as_deref(), Some("Switching feat to fix…"));

        let fx = app.handle_msg(Msg::Synced {
            key: lkey("feat"),
            op: SyncOp::Switch {
                branch: "fix".into(),
            },
            result: Ok("switched to fix".into()),
        });
        assert!(app.busy.is_none());
        assert_eq!(toast_text(&app), "feat: switched to fix");
        assert_eq!(toast_level(&app), Some(ToastLevel::Success));
        assert_eq!(fx, [Effect::ListWorktrees, Effect::LoadBranches]);
    }

    #[test]
    fn switch_form_tab_accepts_and_typing_filters() {
        let mut app = git_app();
        ch(&mut app, 'b');
        type_str(&mut app, "to");
        assert_eq!(switch_form(&app).suggestions, ["topic"]);
        app.handle_key(ctrl('n'));
        press(&mut app, KeyCode::Tab);
        assert_eq!(switch_form(&app).branch.value(), "topic");
        assert_eq!(switch_form(&app).suggestion, None);
        app.handle_paste("x");
        assert_eq!(switch_form(&app).branch.value(), "topicx");
        assert_empty(&switch_form(&app).suggestions);
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn switch_form_validates_and_creates_new_branches() {
        let mut app = git_app();
        ch(&mut app, 'b');
        assert_empty(&press(&mut app, KeyCode::Enter));
        assert_eq!(
            switch_form(&app).error.as_deref(),
            Some("type or pick a branch")
        );
        type_str(&mut app, "main");
        assert!(switch_form(&app).error.is_none(), "typing clears the error");
        press(&mut app, KeyCode::Enter);
        let err = switch_form(&app).error.clone().unwrap_or_default();
        assert!(err.contains("checked out in another worktree"), "{err}");

        set_switch_input(&mut app, "feat");
        assert_eq!(
            app.plan_switch(switch_form(&app)).unwrap_err(),
            "feat is already checked out here"
        );
        set_switch_input(&mut app, "bad name");
        assert!(app.plan_switch(switch_form(&app)).is_err());

        set_switch_input(&mut app, "new/thing");
        let plan = app.plan_switch(switch_form(&app)).unwrap();
        assert_eq!((plan.branch.as_str(), plan.exists), ("new/thing", false));
        let fx = press(&mut app, KeyCode::Enter);
        assert!(
            matches!(&fx[..], [Effect::Sync { op: SyncOp::Switch { branch }, .. }] if branch == "new/thing")
        );
    }

    #[test]
    fn pull_needs_a_branch_with_an_upstream() {
        let mut app = git_app();
        feat_status(&mut app, StatusSummary::default());
        assert_empty(&ch(&mut app, 'U'));
        assert!(
            toast_text(&app).contains("no upstream"),
            "{}",
            toast_text(&app)
        );

        feat_status(
            &mut app,
            StatusSummary {
                upstream: Some("origin/feat".into()),
                ..StatusSummary::default()
            },
        );
        let fx = ch(&mut app, 'U');
        assert_eq!(
            fx,
            [Effect::Sync {
                key: lkey("feat"),
                path: lpath("feat"),
                op: SyncOp::Pull,
            }]
        );
        assert_eq!(app.busy.as_deref(), Some("Pulling feat…"));
        app.handle_msg(Msg::Synced {
            key: lkey("feat"),
            op: SyncOp::Pull,
            result: Err("boom".into()),
        });
        assert_eq!(toast_text(&app), "pull in feat failed: boom");
        assert_eq!(toast_level(&app), Some(ToastLevel::Error));
    }

    #[test]
    fn push_starts_a_sync_and_refuses_without_remote_or_branch() {
        let mut app = git_app();
        app.has_remote = false;
        assert_empty(&ch(&mut app, 'O'));
        assert!(
            toast_text(&app).contains("no remote to push to"),
            "{}",
            toast_text(&app)
        );

        app.has_remote = true;
        // A stale snapshot saying nothing is ahead must not stop the push.
        feat_status(
            &mut app,
            StatusSummary {
                upstream: Some("origin/feat".into()),
                ahead: Some(0),
                ..StatusSummary::default()
            },
        );
        assert_eq!(
            ch(&mut app, 'O'),
            [Effect::Sync {
                key: lkey("feat"),
                path: lpath("feat"),
                op: SyncOp::Push,
            }]
        );
        assert_eq!(app.busy.as_deref(), Some("Pushing feat…"));
        assert_empty(&ch(&mut app, 'O'));

        app.handle_msg(Msg::Synced {
            key: lkey("feat"),
            op: SyncOp::Push,
            result: Ok("pushed 1 commit to origin/feat".into()),
        });
        assert_eq!(toast_text(&app), "feat: pushed 1 commit to origin/feat");

        let feat = app
            .worktrees
            .iter_mut()
            .find(|w| w.info.key == lkey("feat"))
            .expect("feat listed");
        feat.info.branch = None;
        assert_empty(&ch(&mut app, 'O'));
        assert!(
            toast_text(&app).contains("is detached"),
            "{}",
            toast_text(&app)
        );
    }

    #[test]
    fn rebase_confirms_onto_the_base_and_refuses_dirty_or_base_worktrees() {
        let mut app = git_app();
        ch(&mut app, 'B');
        let Mode::Confirm {
            kind: ConfirmKind::Rebase { onto, .. },
            ..
        } = &app.mode
        else {
            panic!("{:?}", app.mode);
        };
        assert_eq!(onto, "main");
        let fx = ch(&mut app, 'y');
        assert_eq!(
            fx,
            [Effect::Sync {
                key: lkey("feat"),
                path: lpath("feat"),
                op: SyncOp::Rebase {
                    onto: "main".into()
                },
            }]
        );
        assert_eq!(app.busy.as_deref(), Some("Rebasing feat onto main…"));
        app.busy = None;

        feat_status(
            &mut app,
            StatusSummary {
                modified: 1,
                ..StatusSummary::default()
            },
        );
        ch(&mut app, 'B');
        assert!(matches!(app.mode, Mode::Normal));
        assert!(toast_text(&app).contains("uncommitted changes"));

        select(&mut app, "main");
        ch(&mut app, 'B');
        assert!(matches!(app.mode, Mode::Normal));
        assert!(toast_text(&app).contains("is the base branch"));
    }

    #[test]
    fn git_actions_wait_for_claude() {
        let mut app = git_app();
        give_claude(&mut app, &lkey("feat"), Some(crun(RunState::Running)));
        for key in ['b', 'U', 'B'] {
            app.toast = None;
            assert_empty(&ch(&mut app, key));
            assert!(matches!(app.mode, Mode::Normal));
            assert!(toast_text(&app).contains("Claude is working"), "{key}");
        }
    }

    #[test]
    fn nothing_else_touches_a_worktree_while_git_runs_there() {
        let mut app = git_app();
        feat_status(
            &mut app,
            StatusSummary {
                upstream: Some("origin/feat".into()),
                ..StatusSummary::default()
            },
        );
        assert_eq!(ch(&mut app, 'U').len(), 1, "the pull starts");
        // Another git action waits for any mutation in flight.
        assert_empty(&ch(&mut app, 'B'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(toast_text(&app), "Wait for “Pulling feat” to finish");
        // Claude, merging, removing and publishing wait for this worktree.
        for key in ['c', 'm', 'd'] {
            app.toast = None;
            ch(&mut app, key);
            assert!(matches!(app.mode, Mode::Normal), "{key}: {:?}", app.mode);
            assert_eq!(
                toast_text(&app),
                "Wait for the pull in feat to finish",
                "{key}"
            );
        }
        assert_eq!(
            app.sync_running(&lkey("feat")).as_deref(),
            Some("Wait for the pull in feat to finish")
        );
        assert_eq!(app.sync_running(&WorktreeKey::Main), None);

        app.handle_msg(Msg::Synced {
            key: lkey("feat"),
            op: SyncOp::Pull,
            result: Ok("already up to date".into()),
        });
        assert_eq!(app.sync_running(&lkey("feat")), None);
        ch(&mut app, 'c');
        assert!(matches!(app.mode, Mode::ClaudePrompt(_)));
    }

    #[test]
    fn switching_branches_drops_the_merge_record() {
        let mut app = git_app();
        set_meta(&mut app, &lkey("feat"), |m| {
            m.merged = Some(crate::meta::MergeRecord {
                into: "main".into(),
                branch: "feat".into(),
                head: "a".repeat(40),
                at: 1,
            });
        });
        let op = SyncOp::Switch {
            branch: "next".into(),
        };
        let fx = app.handle_msg(Msg::Synced {
            key: lkey("feat"),
            op: op.clone(),
            result: Ok("created branch next".into()),
        });
        assert!(app.meta_of(&lkey("feat")).merged.is_none());
        assert!(fx.iter().any(|e| matches!(e, Effect::SaveMeta(_))));

        // A failed switch changes nothing.
        set_meta(&mut app, &lkey("feat"), |m| {
            m.merged = Some(crate::meta::MergeRecord::default());
        });
        app.handle_msg(Msg::Synced {
            key: lkey("feat"),
            op,
            result: Err("boom".into()),
        });
        assert!(app.meta_of(&lkey("feat")).merged.is_some());
    }

    #[test]
    fn notes_from_publishing_are_shown() {
        let mut app = app_with(&["a"]);
        app.handle_msg(Msg::Published {
            key: lkey("a"),
            result: Ok(crate::review::PublishOutcome {
                committed: true,
                remote: "origin".into(),
                pr_url: "https://github.com/o/r/pull/9".into(),
                created: true,
                notes: vec!["Claude could not write the commit message (x)".into()],
            }),
        });
        assert_eq!(toast_level(&app), Some(ToastLevel::Info));
        assert!(toast_text(&app).ends_with("— Claude could not write the commit message (x)"));
    }
}

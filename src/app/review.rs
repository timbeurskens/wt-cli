//! Landing work: the review view and its queue, local merges
//! between worktrees, pull requests (status from `gh`, publishing) and the
//! cleanup of merged worktrees. Same rules as the rest of `App`: pure state
//! transitions that return effects.

use std::collections::HashMap;
use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{App, ClaudeForm, ConfirmKind, Effect, Mode, PAGE};
use crate::claude::ClaudeRun;
use crate::github::{self, PrError, PullRequest};
use crate::merge::{self, CleanTarget, MergeOutcome, MergeRequest, MergeStyle};
use crate::meta::WorkState;
use crate::model::{GitSnapshot, Load, Worktree, WorktreeKey};
use crate::review::{self, Excerpt, PublishOutcome, PublishRequest, ReviewDiff};
use crate::semantic::{RowId, SummaryRow};

/// Lines moved by a page in the review view.
pub const REVIEW_PAGE: usize = PAGE * 2;
/// Lines of Claude's result the review view shows above the diff.
pub const RESULT_LINES: usize = 6;
/// Lines of the diff kept above a selected entity scrolled into view.
const FOCUS_CONTEXT: usize = 3;

/// Pull requests as last fetched with `gh`.
#[derive(Debug, Clone, Default)]
pub struct GithubState {
    /// Open/merged/closed PRs by head branch (see [`github::by_branch`]).
    pub prs: HashMap<String, PullRequest>,
    /// The last fetch failed (data from before is kept).
    pub error: Option<String>,
    /// PRs are unavailable here (no remote, no `gh`, not logged in); no
    /// automatic fetches until a manual refresh.
    pub disabled: Option<String>,
    /// At least one fetch succeeded.
    pub loaded: bool,
    pub(super) inflight: bool,
    pub(super) last_refresh: i64,
}

/// The review view: one worktree with its diff against the base branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewView {
    pub key: WorktreeKey,
    pub name: String,
    pub path: PathBuf,
    pub diff: Load<ReviewDiff>,
    /// First visible line of the diff pane.
    pub scroll: usize,
    /// Selected change-summary row (index into `SemanticSummary::rows`);
    /// `None` shows the whole line diff.
    pub selected: Option<usize>,
    /// The selected row's part of the line diff (`Some` exactly when
    /// `selected` is).
    pub excerpt: Option<Excerpt>,
    /// Row to select again once a reloaded diff arrives.
    pub reselect: Option<RowId>,
}

impl ReviewView {
    /// Select `row` (`None`: the whole line diff) and show it from the top,
    /// or from just above the entity when it starts more than a page down.
    fn select(&mut self, row: Option<usize>) {
        let excerpt = match (&self.diff, row) {
            (Load::Ready(diff), Some(i)) => diff
                .semantic
                .rows()
                .get(i)
                .map(|&r| review::excerpt(diff, r)),
            _ => None,
        };
        self.selected = excerpt.is_some().then_some(row).flatten();
        self.scroll = excerpt
            .as_ref()
            .and_then(Excerpt::focus_start)
            .filter(|&line| line >= PAGE)
            .map_or(0, |line| line - FOCUS_CONTEXT);
        self.excerpt = excerpt;
    }

    fn rows(&self) -> Vec<SummaryRow> {
        self.diff
            .ready()
            .map_or_else(Vec::new, |d| d.semantic.rows())
    }

    /// The previous (`forward == false`) or next non-cosmetic entity row.
    fn entity_row(&self, forward: bool) -> Option<usize> {
        let diff = self.diff.ready()?;
        let rows = diff.semantic.rows();
        let wanted = |&(_, row): &(usize, &SummaryRow)| matches!(row, SummaryRow::Entity(e) if !diff.semantic.entities[*e].cosmetic);
        let mut candidates = rows.iter().enumerate().filter(wanted).map(|(i, _)| i);
        match (self.selected, forward) {
            (None, true) => candidates.next(),
            (None, false) => candidates.next_back(),
            (Some(cur), true) => candidates.find(|&i| i > cur),
            (Some(cur), false) => candidates.rfind(|&i| i < cur),
        }
    }
}

/// What a mouse event in the review view asks for (hit-testing is the
/// renderer's job, see `ui::ReviewPanes::mouse`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewMouse {
    /// Select this change-summary row.
    Select(usize),
    /// Scroll the diff pane to this line.
    ScrollDiffTo(usize),
}

impl App {
    /// Whether the terminal should report mouse events: only while the
    /// review view itself has the screen, never under its dialogs.
    pub fn wants_mouse(&self) -> bool {
        matches!(self.mode, Mode::Review(_))
    }

    /// Apply a mouse action to the review view; ignored anywhere else.
    pub fn handle_mouse(&mut self, action: ReviewMouse) -> Vec<Effect> {
        let max = match &self.mode {
            Mode::Review(view) => self.review_max_scroll(view),
            _ => return Vec::new(),
        };
        if let Mode::Review(view) = &mut self.mode {
            match action {
                ReviewMouse::Select(row) if row < view.rows().len() => view.select(Some(row)),
                ReviewMouse::Select(_) => {}
                ReviewMouse::ScrollDiffTo(line) => view.scroll = line.min(max),
            }
        }
        Vec::new()
    }

    /// Upper bound of the review view's `scroll`: the shown lines plus the
    /// note below them.
    pub fn review_max_scroll(&self, view: &ReviewView) -> usize {
        match (&view.diff, &view.excerpt) {
            (Load::Ready(_), Some(excerpt)) => excerpt.lines + 1,
            (Load::Ready(d), None) => d.patch.len() + 1,
            _ => 0,
        }
    }
}

/// A worktree the merge dialog offers as target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeTarget {
    pub key: WorktreeKey,
    pub branch: String,
    pub path: PathBuf,
    /// Has uncommitted changes to tracked files (a merge would be refused).
    pub dirty: bool,
}

/// "Merge into…" dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeForm {
    pub key: WorktreeKey,
    pub source_path: PathBuf,
    pub source_branch: String,
    pub targets: Vec<MergeTarget>,
    /// Index into `targets`.
    pub selected: usize,
    pub style: MergeStyle,
    /// Uncommitted changes in the source (committed first with `subject`).
    pub changes: usize,
    /// Commit subject for those changes and the merge.
    pub subject: String,
    pub error: Option<String>,
}

impl App {
    // ------------------------------------------------------------ PRs

    /// The PR of `wt`'s branch, if one is known.
    pub fn pr_of(&self, wt: &Worktree) -> Option<&PullRequest> {
        wt.info.branch.as_ref().and_then(|b| self.github.prs.get(b))
    }

    /// `LoadPrs` unless one is in flight or PRs are off. `manual` (the user
    /// pressed refresh) retries even after a permanent failure.
    pub(super) fn load_prs(&mut self, manual: bool) -> Option<Effect> {
        if !self.has_remote {
            self.github.disabled = Some("the repository has no remote".to_owned());
            return None;
        }
        if self.github.inflight
            || (!manual && (self.github.disabled.is_some() || self.config.github_refresh_secs == 0))
        {
            return None;
        }
        self.github.inflight = true;
        self.github.last_refresh = self.now;
        Some(Effect::LoadPrs)
    }

    /// Periodic PR refresh, every `github_refresh_secs`.
    pub(super) fn pr_tick(&mut self) -> Option<Effect> {
        let interval = i64::try_from(self.config.github_refresh_secs).unwrap_or(i64::MAX);
        let due = interval > 0 && self.now.saturating_sub(self.github.last_refresh) >= interval;
        if due { self.load_prs(false) } else { None }
    }

    pub(super) fn apply_prs(&mut self, result: Result<Vec<PullRequest>, PrError>) {
        self.github.inflight = false;
        match result {
            Ok(prs) => {
                self.github.prs = github::by_branch(prs);
                self.github.error = None;
                self.github.disabled = None;
                self.github.loaded = true;
            }
            Err(e) if e.permanent => {
                self.github.prs.clear();
                self.github.disabled = Some(e.message);
            }
            Err(e) => self.github.error = Some(e.message),
        }
    }

    /// `a`: set the state the selected worktree's PR suggests.
    pub(super) fn apply_pr_state(&mut self) -> Vec<Effect> {
        let Some(wt) = self.selected() else {
            return Vec::new();
        };
        let (key, name) = (wt.info.key.clone(), wt.display_name());
        let Some(pr) = self.pr_of(wt) else {
            let why = self
                .github
                .disabled
                .as_deref()
                .map_or_else(String::new, |d| format!(" ({d})"));
            self.info(format!("No pull request known for {name}{why}"));
            return Vec::new();
        };
        let reason = github::suggestion_reason(pr);
        let Some(state) = github::suggested_state(pr, self.meta_of(&key).state) else {
            self.info(format!("{reason} — nothing to change"));
            return Vec::new();
        };
        let effects = self.update_meta(&key, |m| m.state = state);
        self.success(format!("{name} → {state} ({reason})"));
        effects
    }

    // ---------------------------------------------------- review queue

    /// The review queue: worktrees with a finished Claude run (oldest
    /// finished first), then those with changes against the base branch in
    /// list order; never one where Claude is starting or running.
    pub fn review_queue(&self) -> Vec<WorktreeKey> {
        let reviewable = |w: &Worktree| w.info.has_checkout() && !self.claude_busy(&w.info.key);
        let mut runs: Vec<(&WorktreeKey, &ClaudeRun)> = self
            .worktrees
            .iter()
            .filter(|w| reviewable(w))
            .filter_map(|w| {
                let run = self.claude.get(&w.info.key)?;
                run.state.is_finished().then_some((&w.info.key, run))
            })
            .collect();
        runs.sort_by_key(|(key, run)| (run.finished_at, (*key).clone()));
        let mut queue: Vec<WorktreeKey> = runs.into_iter().map(|(k, _)| k.clone()).collect();
        let hidden = (0..self.worktrees.len()).filter(|i| !self.view.contains(i));
        for i in self.view.iter().copied().chain(hidden) {
            let Some(wt) = self.worktrees.get(i) else {
                continue;
            };
            let changed = wt.snapshot.ready().is_some_and(GitSnapshot::has_changes);
            if changed && reviewable(wt) && !queue.contains(&wt.info.key) {
                queue.push(wt.info.key.clone());
            }
        }
        queue
    }

    /// `R`: the review view of the selected worktree, whether or not it is
    /// queued.
    pub(super) fn open_review(&mut self) -> Vec<Effect> {
        let Some(wt) = self.selected() else {
            if let Some(first) = self.review_queue().first() {
                return self.enter_review(&first.clone(), None);
            }
            self.info("Nothing to review");
            return Vec::new();
        };
        if !wt.info.has_checkout() {
            self.info(format!("{} has no checkout to review", wt.display_name()));
            return Vec::new();
        }
        let key = wt.info.key.clone();
        self.enter_review(&key, None)
    }

    /// Show `key` in the review view and load its diff; `reselect` is the
    /// row to select again once it has arrived.
    fn enter_review(&mut self, key: &WorktreeKey, reselect: Option<RowId>) -> Vec<Effect> {
        let Some(wt) = self.worktree(key) else {
            return Vec::new();
        };
        let (name, path) = (wt.display_name(), wt.info.path.clone());
        if let Some(pos) = self
            .view
            .iter()
            .position(|&i| self.worktrees.get(i).is_some_and(|w| &w.info.key == key))
        {
            self.selected = pos;
        }
        self.mode = Mode::Review(ReviewView {
            key: key.clone(),
            name,
            path: path.clone(),
            diff: Load::Pending,
            scroll: 0,
            selected: None,
            excerpt: None,
            reselect,
        });
        vec![Effect::LoadDiff {
            key: key.clone(),
            path,
            base: self.default_base.clone(),
        }]
    }

    /// The review entry after `current` (wrapping; `current` itself when
    /// it is the only one), the front of the queue when `current` is not
    /// queued, or back to the list once the queue is empty.
    fn advance_review(&mut self, current: &WorktreeKey) -> Vec<Effect> {
        let queue = self.review_queue();
        let next = match queue.iter().position(|k| k == current) {
            Some(i) => queue.get((i + 1) % queue.len()),
            None => queue.first(),
        };
        if let Some(key) = next.cloned() {
            self.enter_review(&key, None)
        } else {
            self.mode = Mode::Normal;
            self.success("Review queue is empty");
            Vec::new()
        }
    }

    /// Run after every key and message: once an action started from the
    /// review view is over (its modal closed, no operation in flight),
    /// re-open the view — on the next entry when the work was accepted,
    /// else at the same worktree while it can still be reviewed (the action
    /// was cancelled or failed), else at the front of the queue.
    pub(super) fn return_to_review(&mut self) -> Vec<Effect> {
        if !matches!(self.mode, Mode::Normal) || self.busy.is_some() {
            return Vec::new();
        }
        let accepted = std::mem::take(&mut self.review_accepted);
        let Some(key) = self.review_origin.take() else {
            return Vec::new();
        };
        let reviewable = self
            .worktree(&key)
            .is_some_and(|w| w.info.has_checkout() && !self.claude_busy(&key));
        if reviewable && !accepted {
            self.enter_review(&key, None)
        } else {
            self.advance_review(&key)
        }
    }

    pub(super) fn apply_diff(
        &mut self,
        key: &WorktreeKey,
        path: &std::path::Path,
        result: Result<ReviewDiff, String>,
    ) {
        if let Mode::Review(view) = &mut self.mode
            && &view.key == key
            && view.path == path
        {
            view.diff = match result {
                Ok(diff) => Load::Ready(diff),
                Err(e) => Load::Failed(e),
            };
            let row = view
                .reselect
                .take()
                .zip(view.diff.ready())
                .and_then(|(id, diff)| diff.semantic.find_row(&id));
            view.select(row);
        }
    }

    pub(super) fn key_review(&mut self, key: KeyEvent, mut view: ReviewView) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let max = self.review_max_scroll(&view);
        let last_row = view.rows().len().checked_sub(1);
        match key.code {
            KeyCode::Esc if view.selected.is_some() => view.select(None),
            KeyCode::Esc | KeyCode::Char('q') => return Vec::new(),
            KeyCode::Char('d') if ctrl => view.scroll = (view.scroll + REVIEW_PAGE).min(max),
            KeyCode::Char('u') if ctrl => view.scroll = view.scroll.saturating_sub(REVIEW_PAGE),
            KeyCode::Char('j') | KeyCode::Down => {
                if let Some(last) = last_row {
                    view.select(Some(view.selected.map_or(0, |i| (i + 1).min(last))));
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if last_row.is_some() {
                    view.select(Some(view.selected.map_or(0, |i| i.saturating_sub(1))));
                }
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                view.scroll = (view.scroll + REVIEW_PAGE).min(max);
            }
            KeyCode::PageUp => view.scroll = view.scroll.saturating_sub(REVIEW_PAGE),
            KeyCode::Char('}' | '{') => {
                if let Some(row) = view.entity_row(key.code == KeyCode::Char('}')) {
                    view.select(Some(row));
                }
            }
            KeyCode::Char('g') | KeyCode::Home => view.scroll = 0,
            KeyCode::Char('G') | KeyCode::End => view.scroll = max,
            KeyCode::Char('n' | ']') | KeyCode::Tab => return self.step_review(&view.key, true),
            KeyCode::Char('p' | '[') | KeyCode::BackTab => {
                return self.step_review(&view.key, false);
            }
            KeyCode::Char('r') => {
                let reselect = view
                    .selected
                    .zip(view.diff.ready())
                    .and_then(|(i, d)| d.semantic.rows().get(i).map(|&r| d.semantic.row_id(r)));
                return self.enter_review(&view.key, reselect);
            }
            KeyCode::Char('a') => {
                self.review_origin = Some(view.key.clone());
                return if self.has_remote {
                    self.open_publish(&view.key)
                } else {
                    self.open_merge_form(&view.key)
                };
            }
            KeyCode::Char('m') => {
                self.review_origin = Some(view.key.clone());
                return self.open_merge_form(&view.key);
            }
            KeyCode::Char('c' | 'x') if self.claude_busy(&view.key) => {
                self.info(format!("Claude is still working in {}", view.name));
            }
            KeyCode::Char('c') => {
                self.review_origin = Some(view.key.clone());
                return self.review_follow_up(view);
            }
            KeyCode::Char('x') => return self.review_dismiss(view),
            KeyCode::Char('d') => {
                self.open_remove_for(&view.key);
                if matches!(self.mode, Mode::Confirm { .. }) {
                    self.review_origin = Some(view.key);
                } else {
                    self.mode = Mode::Review(view);
                }
                return Vec::new();
            }
            KeyCode::Char('o') => {
                let effect = Effect::OpenEditor(view.path.clone());
                self.mode = Mode::Review(view);
                return vec![effect];
            }
            KeyCode::Char('C') => {
                let session = self.claude_of(&view.key).and_then(|r| r.session_id.clone());
                let effect = Effect::OpenClaude {
                    path: view.path.clone(),
                    session,
                };
                self.mode = Mode::Review(view);
                return vec![effect];
            }
            _ => {}
        }
        self.mode = Mode::Review(view);
        Vec::new()
    }

    /// Move one position forward or back through the queue (wrapping);
    /// from a worktree that is not queued, to the front.
    fn step_review(&mut self, current: &WorktreeKey, forward: bool) -> Vec<Effect> {
        let queue = self.review_queue();
        if queue.is_empty() {
            return self.advance_review(current);
        }
        let n = queue.len();
        let next = match queue.iter().position(|k| k == current) {
            Some(i) if forward => (i + 1) % n,
            Some(i) => (i + n - 1) % n,
            None => 0,
        };
        self.enter_review(&queue[next].clone(), None)
    }

    /// `x` in review: mark the run as reviewed (drop its record), go on.
    fn review_dismiss(&mut self, view: ReviewView) -> Vec<Effect> {
        let key = &view.key;
        let Some(dismissed) = self.dismiss_run(key) else {
            self.mode = Mode::Review(view);
            self.info("No Claude run to dismiss");
            return Vec::new();
        };
        let mut effects = vec![dismissed];
        let name = self.name_of(key);
        effects.extend(self.advance_review(key));
        if matches!(self.mode, Mode::Review(_)) {
            self.info(format!("Dismissed the run in {name}"));
        }
        effects
    }

    /// `c` in review: follow-up prompt continuing the run's session.
    fn review_follow_up(&mut self, view: ReviewView) -> Vec<Effect> {
        let session = self.claude_of(&view.key).and_then(|r| r.session_id.clone());
        let mut form = ClaudeForm::new(view.key.clone(), view.name.clone(), view.path, session);
        form.continue_session = form.session.is_some();
        self.mode = Mode::ClaudePrompt(form);
        Vec::new()
    }

    // ------------------------------------------------------------ merge

    /// `m`: the merge dialog for the selected worktree.
    pub(super) fn merge_selected(&mut self) -> Vec<Effect> {
        match self.selected_key() {
            Some(key) => self.open_merge_form(&key),
            None => Vec::new(),
        }
    }

    /// Open the "merge into…" dialog for `key`, or explain why not.
    pub(super) fn open_merge_form(&mut self, key: &WorktreeKey) -> Vec<Effect> {
        match self.merge_form(key) {
            Ok(form) => {
                self.mode = Mode::MergeInto(form);
                Vec::new()
            }
            Err(why) => {
                self.error(why);
                Vec::new()
            }
        }
    }

    fn merge_form(&self, key: &WorktreeKey) -> Result<MergeForm, String> {
        let wt = self.worktree(key).ok_or("worktree not found")?;
        let name = wt.display_name();
        let branch = wt
            .info
            .branch
            .clone()
            .ok_or_else(|| format!("{name} is detached — there is no branch to merge"))?;
        if !wt.info.has_checkout() {
            return Err(format!("{name} has no checkout"));
        }
        if self.claude_busy(key) {
            return Err(format!("Claude is still working in {name}"));
        }
        if let Some(why) = self.sync_running(key) {
            return Err(why);
        }
        let candidates = merge::targets(self.worktrees.iter().map(|w| &w.info), key);
        let default =
            merge::default_target(&candidates, self.default_base.as_deref()).map(|w| w.key.clone());
        let targets: Vec<MergeTarget> = candidates
            .iter()
            .map(|info| {
                let dirty = self
                    .worktree(&info.key)
                    .and_then(|w| w.snapshot.ready())
                    .is_some_and(|s| s.status.has_tracked_changes());
                MergeTarget {
                    key: info.key.clone(),
                    branch: info.branch.clone().unwrap_or_default(),
                    path: info.path.clone(),
                    dirty,
                }
            })
            .collect();
        if targets.is_empty() {
            return Err(format!(
                "No other worktree to merge {name} into — check out the target branch in one first"
            ));
        }
        let selected = default
            .and_then(|k| targets.iter().position(|t| t.key == k))
            .unwrap_or(0);
        let changes = wt.snapshot.ready().map_or(0, |s| s.status.change_count());
        let prompt = self.claude_of(key).map(|r| r.prompt.as_str());
        Ok(MergeForm {
            key: key.clone(),
            source_path: wt.info.path.clone(),
            subject: merge::subject(&self.meta_of(key), prompt, &branch),
            source_branch: branch,
            targets,
            selected,
            style: self.config.merge_style,
            changes,
            error: None,
        })
    }

    /// Claude is starting or running in `key`.
    pub(super) fn claude_busy(&self, key: &WorktreeKey) -> bool {
        self.claude_starting(key) || self.claude_of(key).is_some_and(ClaudeRun::is_running)
    }

    pub(super) fn key_merge_form(&mut self, key: KeyEvent, mut form: MergeForm) -> Vec<Effect> {
        let n = form.targets.len().max(1);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Vec::new(),
            KeyCode::Enter | KeyCode::Char('y') => return self.submit_merge(form),
            KeyCode::Char('j') | KeyCode::Down => form.selected = (form.selected + 1) % n,
            KeyCode::Char('k') | KeyCode::Up => form.selected = (form.selected + n - 1) % n,
            KeyCode::Char('s' | ' ') | KeyCode::Tab => {
                form.style = form.style.next();
            }
            KeyCode::Char(c) => {
                if let Some(i) = super::digit_index(c, form.targets.len()) {
                    form.selected = i;
                }
            }
            _ => {}
        }
        form.error = None;
        self.mode = Mode::MergeInto(form);
        Vec::new()
    }

    fn submit_merge(&mut self, mut form: MergeForm) -> Vec<Effect> {
        let Some(target) = form.targets.get(form.selected).cloned() else {
            return Vec::new();
        };
        let refusal = if target.dirty {
            Some(format!(
                "{} has uncommitted changes — commit or stash them first",
                target.branch
            ))
        } else if self.claude_busy(&target.key) {
            Some(format!("Claude is working in {}", target.branch))
        } else {
            self.sync_running(&target.key)
        };
        if let Some(why) = refusal {
            form.error = Some(why);
            self.mode = Mode::MergeInto(form);
            return Vec::new();
        }
        self.busy = Some(format!(
            "Merging {} into {}…",
            form.source_branch, target.branch
        ));
        let req = MergeRequest {
            source_path: form.source_path,
            message: merge::commit_message(form.style, &form.source_branch, &form.subject),
            source_branch: form.source_branch,
            target_path: target.path,
            target_branch: target.branch,
            style: form.style,
            commit_first: Some(form.subject),
        };
        vec![Effect::Merge {
            key: form.key,
            target: target.key,
            req,
        }]
    }

    pub(super) fn apply_merged(
        &mut self,
        key: &WorktreeKey,
        target: &WorktreeKey,
        target_branch: &str,
        result: Result<MergeOutcome, String>,
    ) -> Vec<Effect> {
        self.busy = None;
        let name = self.name_of(key);
        match result {
            Ok(outcome) => {
                let (is_main, now) = (*key == WorktreeKey::Main, self.now);
                let mut effects = self.update_meta(key, |m| {
                    merge::mark_merged(m, is_main, target_branch, &outcome, now);
                });
                effects.extend(self.accepted(key));
                let n = outcome.commits;
                let noun = if n == 1 { "commit" } else { "commits" };
                let committed = if outcome.committed {
                    " (uncommitted changes committed first)"
                } else {
                    ""
                };
                self.success_with_notes(
                    format!(
                        "Merged {name} into {target_branch}: {n} {noun}{committed} — M cleans it up"
                    ),
                    &outcome.notes,
                );
                let snapshots = [key, target]
                    .into_iter()
                    .filter_map(|k| Some((k.clone(), self.worktree(k)?.info.path.clone())))
                    .collect();
                effects.push(Effect::LoadSnapshots(snapshots));
                effects
            }
            Err(e) => {
                self.error(format!("Merging {name} failed: {e}"));
                self.refresh(false)
            }
        }
    }

    /// `key`'s work was accepted: drop the record of its finished Claude run
    /// and have the review view move on to the next entry.
    fn accepted(&mut self, key: &WorktreeKey) -> Option<Effect> {
        if self.review_origin.as_ref() == Some(key) {
            self.review_accepted = true;
        }
        if self.claude_of(key).is_some_and(|r| r.state.is_finished()) {
            self.dismiss_run(key)
        } else {
            None
        }
    }

    /// Forget the Claude run in `key` (if any) and have its record deleted.
    pub(super) fn dismiss_run(&mut self, key: &WorktreeKey) -> Option<Effect> {
        self.claude.remove(key)?;
        Some(Effect::DismissClaude {
            key: key.clone(),
            epoch: self.bump_claude_epoch(key),
        })
    }

    // ---------------------------------------------------------- publish

    /// Confirm dialog for publishing `key` as a pull request.
    fn open_publish(&mut self, key: &WorktreeKey) -> Vec<Effect> {
        let Some(wt) = self.worktree(key) else {
            return Vec::new();
        };
        let name = wt.display_name();
        let Some(branch) = wt.info.branch.clone() else {
            self.error(format!(
                "{name} is detached — there is no branch to publish"
            ));
            return Vec::new();
        };
        if let Some(why) = self.sync_running(key) {
            self.error(why);
            return Vec::new();
        }
        let meta = self.meta_of(key);
        let run = self.claude_of(key);
        let subject = merge::subject(&meta, run.map(|r| r.prompt.as_str()), &branch);
        let req = PublishRequest {
            path: wt.info.path.clone(),
            base: self
                .default_base
                .as_deref()
                .map(|b| merge::local_branch_of(b).to_owned()),
            title: subject,
            body: review::pr_body(
                &meta.purpose,
                run.map(|r| r.prompt.as_str()),
                run.and_then(|r| r.result.as_deref()),
            ),
            branch,
        };
        let changes = wt.snapshot.ready().map_or(0, |s| s.status.change_count());
        let existing = self
            .pr_of(wt)
            .filter(|p| p.state.is_open())
            .map(|p| p.number);
        self.mode = Mode::Confirm {
            kind: ConfirmKind::Publish {
                key: key.clone(),
                name,
                req,
                changes,
                existing,
            },
            hint: None,
        };
        Vec::new()
    }

    pub(super) fn apply_published(
        &mut self,
        key: &WorktreeKey,
        result: Result<PublishOutcome, String>,
    ) -> Vec<Effect> {
        self.busy = None;
        let name = self.name_of(key);
        match result {
            Ok(out) => {
                let url = out.pr_url.clone();
                let mut effects = self.update_meta(key, |m| {
                    if m.link.as_deref().is_none_or(str::is_empty) {
                        m.link = Some(url.clone());
                    }
                    if matches!(m.state, WorkState::Active | WorkState::Planned) {
                        m.state = WorkState::Review;
                    }
                });
                effects.extend(self.accepted(key));
                let verb = if out.created { "Opened" } else { "Updated" };
                self.success_with_notes(format!("{verb} {} for {name}", out.pr_url), &out.notes);
                effects.extend(self.load_prs(true));
                effects.extend(self.refresh(false));
                effects
            }
            Err(e) => {
                self.error(format!("Publishing {name} failed: {e}"));
                self.refresh(false)
            }
        }
    }

    // ---------------------------------------------------------- cleanup

    /// `M`: confirm removing every worktree whose work was merged.
    pub(super) fn open_clean_merged(&mut self) {
        let mut targets: Vec<CleanTarget> = Vec::new();
        let mut skipped: Vec<(String, String)> = Vec::new();
        for wt in &self.worktrees {
            let meta = self.meta_of(&wt.info.key);
            let dirty = wt.snapshot.ready().map(|s| !s.status.is_clean());
            let busy = self.claude_busy(&wt.info.key);
            match merge::cleanable(&wt.info, &meta, self.pr_of(wt), dirty, busy) {
                None => {}
                Some(Err(why)) => skipped.push((wt.display_name(), why)),
                Some(Ok(target)) => targets.push(target),
            }
        }
        if targets.is_empty() {
            let msg = match skipped.as_slice() {
                [] => "No merged worktrees to clean up".to_owned(),
                [(name, why)] => format!("Not cleaning up {name}: {why}"),
                many => format!("{} merged worktrees cannot be cleaned up yet", many.len()),
            };
            self.info(msg);
            return;
        }
        self.mode = Mode::Confirm {
            kind: ConfirmKind::CleanMerged { targets, skipped },
            hint: None,
        };
    }

    pub(super) fn confirm_clean(&mut self, targets: Vec<CleanTarget>) -> Vec<Effect> {
        let n = targets.len();
        self.busy = Some(if n == 1 {
            "Removing 1 merged worktree…".to_owned()
        } else {
            format!("Removing {n} merged worktrees…")
        });
        vec![Effect::CleanMerged(targets)]
    }

    pub(super) fn apply_cleaned(
        &mut self,
        removed: &[WorktreeKey],
        failed: &[(String, String)],
    ) -> Vec<Effect> {
        self.busy = None;
        for key in removed {
            self.meta.remove(key);
            self.claude.remove(key);
        }
        let n = removed.len();
        let noun = if n == 1 { "worktree" } else { "worktrees" };
        match failed {
            [] => self.success(format!("Removed {n} merged {noun} and their branches")),
            [(name, why), ..] => {
                let others = failed.len() - 1;
                let more = if others > 0 {
                    format!(" (+{others} more)")
                } else {
                    String::new()
                };
                self.error(format!(
                    "Removed {n} merged {noun}; {name} was kept: {why}{more}"
                ));
            }
        }
        let mut effects = vec![Effect::SaveMeta(self.meta.clone())];
        effects.extend(self.refresh(true));
        effects
    }
}

//! Git actions on the selected worktree: switch branches, push, pull, and
//! rebase onto the base branch. Same rules as the rest of `App`: pure state
//! transitions that return effects; the git work happens in
//! [`crate::sync`].

use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{App, ConfirmKind, Effect, Mode, SwitchForm};
use crate::git::validate_branch_name;
use crate::merge;
use crate::model::WorktreeKey;
use crate::sync::SyncOp;

/// What submitting the switch form would do (see [`App::plan_switch`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchPlan {
    pub branch: String,
    /// The branch exists locally (else it is created).
    pub exists: bool,
}

impl App {
    /// Why nothing else may touch `key`'s checkout right now: a pull,
    /// rebase or branch switch is running there.
    pub(super) fn sync_running(&self, key: &WorktreeKey) -> Option<String> {
        let op = self.syncing.get(key)?;
        Some(format!(
            "Wait for the {op} in {} to finish",
            self.name_of(key)
        ))
    }

    /// Selected worktree as `(key, name, path, branch)` if git may change
    /// its checkout: it has one, Claude is not working in it, and no other
    /// mutation (git action, merge, publish, …) is in flight. Otherwise an
    /// error toast and `None`.
    fn sync_target(&mut self) -> Option<(WorktreeKey, String, PathBuf, Option<String>)> {
        let wt = self.selected()?;
        let (key, name) = (wt.info.key.clone(), wt.display_name());
        let (path, branch) = (wt.info.path.clone(), wt.info.branch.clone());
        if !wt.info.has_checkout() {
            self.error(format!("{name}: there is no checkout here"));
            return None;
        }
        if self.claude_busy(&key) {
            self.error(format!(
                "Claude is working in {name} — wait for it or stop it first"
            ));
            return None;
        }
        if let Some(busy) = &self.busy {
            let busy = busy.trim_end_matches('…').to_owned();
            self.error(format!("Wait for “{busy}” to finish"));
            return None;
        }
        Some((key, name, path, branch))
    }

    /// Start `op` in `key`'s worktree with `label` as the busy text.
    fn start_sync(
        &mut self,
        key: WorktreeKey,
        path: PathBuf,
        op: SyncOp,
        label: String,
    ) -> Vec<Effect> {
        self.busy = Some(label);
        self.syncing.insert(key.clone(), op.label());
        vec![Effect::Sync { key, path, op }]
    }

    // -------------------------------------------------------------- switch

    /// `b`: the switch-branch form for the selected worktree.
    pub(super) fn open_switch(&mut self) {
        if let Some((key, name, path, branch)) = self.sync_target() {
            let mut form = SwitchForm::new(key, name, path, branch);
            self.update_switch_suggestions(&mut form);
            self.mode = Mode::SwitchBranch(form);
        }
    }

    /// Recompute `form.suggestions`, see [`App::branch_suggestions`].
    pub(super) fn update_switch_suggestions(&self, form: &mut SwitchForm) {
        form.suggestions =
            self.branch_suggestions(form.branch.value(), SwitchForm::MAX_SUGGESTIONS);
        form.suggestion = None;
    }

    /// Validate the switch form: the branch to check out and whether it
    /// exists, or why it cannot be checked out.
    pub fn plan_switch(&self, form: &SwitchForm) -> Result<SwitchPlan, String> {
        let branch = form.choice();
        if branch.is_empty() {
            return Err("type or pick a branch".to_owned());
        }
        if form.current.as_deref() == Some(branch) {
            return Err(format!("{branch} is already checked out here"));
        }
        if let Some(other) = self
            .worktrees
            .iter()
            .find(|w| w.info.branch.as_deref() == Some(branch))
        {
            return Err(format!(
                "{branch} is checked out in another worktree ({})",
                other.info.path.display()
            ));
        }
        let exists = self.branches.iter().any(|b| b == branch);
        if !exists {
            validate_branch_name(branch)?;
        }
        Ok(SwitchPlan {
            branch: branch.to_owned(),
            exists,
        })
    }

    pub(super) fn key_switch_form(&mut self, key: KeyEvent, mut form: SwitchForm) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => return Vec::new(),
            KeyCode::Enter => return self.submit_switch(form),
            KeyCode::Tab => {
                if form.accept_suggestion() {
                    self.update_switch_suggestions(&mut form);
                }
            }
            KeyCode::Char('n') if ctrl => form.highlight_next(),
            KeyCode::Char('p') if ctrl => form.highlight_prev(),
            KeyCode::Down => form.highlight_next(),
            KeyCode::Up => form.highlight_prev(),
            _ => {
                let before = form.branch.value().to_owned();
                if super::edit_input(&mut form.branch, key) && form.branch.value() != before {
                    self.update_switch_suggestions(&mut form);
                }
            }
        }
        form.error = None;
        self.mode = Mode::SwitchBranch(form);
        Vec::new()
    }

    fn submit_switch(&mut self, mut form: SwitchForm) -> Vec<Effect> {
        match self.plan_switch(&form) {
            Err(e) => {
                form.error = Some(e);
                self.mode = Mode::SwitchBranch(form);
                Vec::new()
            }
            Ok(plan) => {
                let label = format!("Switching {} to {}…", form.title, plan.branch);
                let op = SyncOp::Switch {
                    branch: plan.branch,
                };
                self.start_sync(form.key, form.path, op, label)
            }
        }
    }

    // ---------------------------------------------------------------- pull

    /// `U`: pull the selected worktree's branch from its upstream.
    pub(super) fn pull_selected(&mut self) -> Vec<Effect> {
        let Some((key, name, path, branch)) = self.sync_target() else {
            return Vec::new();
        };
        if branch.is_none() {
            self.error(format!("{name} is detached — switch to a branch first (b)"));
            return Vec::new();
        }
        let no_upstream = self
            .worktree(&key)
            .and_then(|w| w.snapshot.ready())
            .is_some_and(|s| s.status.upstream.is_none());
        if no_upstream {
            self.error(format!("{name} has no upstream branch to pull from"));
            return Vec::new();
        }
        self.start_sync(key, path, SyncOp::Pull, format!("Pulling {name}…"))
    }

    // ---------------------------------------------------------------- push

    /// `O`: push the selected worktree's branch. Whether there is anything
    /// to push is left to [`crate::sync`]: the snapshot may predate a commit.
    pub(super) fn push_selected(&mut self) -> Vec<Effect> {
        let Some((key, name, path, branch)) = self.sync_target() else {
            return Vec::new();
        };
        if branch.is_none() {
            self.error(format!("{name} is detached — switch to a branch first (b)"));
            return Vec::new();
        }
        if !self.has_remote {
            self.error(format!("{name}: this repository has no remote to push to"));
            return Vec::new();
        }
        self.start_sync(key, path, SyncOp::Push, format!("Pushing {name}…"))
    }

    // -------------------------------------------------------------- rebase

    /// `B`: confirm rebasing the selected worktree onto the base branch.
    pub(super) fn open_rebase(&mut self) {
        let Some((key, name, path, branch)) = self.sync_target() else {
            return;
        };
        let Some(branch) = branch else {
            self.error(format!("{name} is detached — switch to a branch first (b)"));
            return;
        };
        let Some(onto) = self.default_base.clone() else {
            self.error("No base branch to rebase onto — set default_base in the config");
            return;
        };
        if merge::local_branch_of(&onto) == branch {
            self.error(format!("{name} is the base branch — pull it instead (U)"));
            return;
        }
        let dirty = self
            .worktree(&key)
            .and_then(|w| w.snapshot.ready())
            .is_some_and(|s| s.status.has_tracked_changes());
        if dirty {
            self.error(format!(
                "{name} has uncommitted changes — commit or stash them first"
            ));
            return;
        }
        self.mode = Mode::Confirm {
            kind: ConfirmKind::Rebase {
                key,
                name,
                path,
                onto,
            },
            hint: None,
        };
    }

    pub(super) fn confirm_rebase(
        &mut self,
        key: WorktreeKey,
        name: &str,
        path: PathBuf,
        onto: String,
    ) -> Vec<Effect> {
        let label = format!("Rebasing {name} onto {onto}…");
        self.start_sync(key, path, SyncOp::Rebase { onto }, label)
    }

    // ------------------------------------------------------------- results

    pub(super) fn apply_synced(
        &mut self,
        key: &WorktreeKey,
        op: &SyncOp,
        result: Result<String, String>,
    ) -> Vec<Effect> {
        self.busy = None;
        self.syncing.remove(key);
        let name = self.name_of(key);
        let mut effects = Vec::new();
        match result {
            Ok(summary) => {
                // A merge record describes the branch that was checked out.
                if matches!(op, SyncOp::Switch { .. }) && self.meta_of(key).merged.is_some() {
                    effects = self.update_meta(key, |m| m.merged = None);
                }
                self.success(format!("{name}: {summary}"));
            }
            Err(e) => self.error(format!("{} in {name} failed: {e}", op.label())),
        }
        // Branches move (and may be created): re-read both.
        effects.extend(self.refresh(true));
        effects
    }
}

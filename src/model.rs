//! Core domain types shared across layers.

use std::fmt;

use crate::git::{CommitInfo, StatusSummary, WorktreeInfo};

/// Stable identity of a worktree, used as the metadata key.
///
/// Linked worktrees are identified by their *administrative name*: the
/// directory name under `$GIT_COMMON_DIR/worktrees/<name>`. That name is
/// stable across `git worktree move`, unlike the checkout path or branch.
/// The main worktree has no admin dir and gets its own variant.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum WorktreeKey {
    Main,
    Linked(String),
}

impl fmt::Display for WorktreeKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Main => f.write_str("(main)"),
            Self::Linked(name) => f.write_str(name),
        }
    }
}

/// Git state gathered for one worktree by a background job.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitSnapshot {
    pub status: StatusSummary,
    /// Most recent commits on HEAD, newest first (at most ~10).
    pub commits: Vec<CommitInfo>,
    /// Commits on HEAD that are not on the base branch; `None` without a
    /// base branch or HEAD.
    pub ahead_of_base: Option<usize>,
}

impl GitSnapshot {
    /// Uncommitted or untracked files, or commits not on the base branch.
    pub fn has_changes(&self) -> bool {
        !self.status.is_clean() || self.ahead_of_base.is_some_and(|n| n > 0)
    }

    /// Unix timestamp of the newest commit, if any.
    pub fn last_activity(&self) -> Option<i64> {
        self.commits.first().map(|c| c.timestamp)
    }
}

/// Asynchronously loaded value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Load<T> {
    #[default]
    Pending,
    Ready(T),
    Failed(String),
}

impl<T> Load<T> {
    pub fn ready(&self) -> Option<&T> {
        match self {
            Self::Ready(v) => Some(v),
            _ => None,
        }
    }
}

/// A worktree as presented in the UI: git facts plus loaded snapshot.
/// Metadata is *not* duplicated here — it lives in `App::meta` keyed by
/// `info.key`, the single source of truth.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    pub info: WorktreeInfo,
    pub snapshot: Load<GitSnapshot>,
}

impl Worktree {
    pub fn new(info: WorktreeInfo) -> Self {
        Self {
            info,
            snapshot: Load::Pending,
        }
    }

    /// Human-friendly name: the branch if any, else the directory name,
    /// else the full path.
    pub fn display_name(&self) -> String {
        if let Some(branch) = &self.info.branch {
            return branch.clone();
        }
        self.info.path.file_name().map_or_else(
            || self.info.path.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        )
    }
}

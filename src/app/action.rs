//! Side effects requested by the state machine and messages fed back to it.
//!
//! `App` never performs I/O. Every key press / message returns a list of
//! [`Effect`]s that the runtime executes (mostly on worker threads); results
//! come back as [`Msg`]s.

use std::path::PathBuf;

use crate::git::{NewWorktree, WorktreeInfo};
use crate::meta::{MetaFile, WorktreeMeta};
use crate::model::{GitSnapshot, WorktreeKey};

/// Work for the runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Re-list worktrees → [`Msg::Worktrees`] (the runtime also re-reads the
    /// metadata file → [`Msg::Meta`]).
    ListWorktrees,
    /// Load a [`GitSnapshot`] for each worktree → one [`Msg::Snapshot`] each.
    LoadSnapshots(Vec<(WorktreeKey, PathBuf)>),
    /// Load local branch names → [`Msg::Branches`].
    LoadBranches,
    /// Persist metadata to disk. On failure the runtime sends
    /// `Msg::OpResult { label: "save metadata", result: Err(..), refresh: false }`.
    SaveMeta(MetaFile),
    /// Create a worktree, then → [`Msg::Created`] carrying `meta` and `branch` back.
    Create {
        req: NewWorktree,
        meta: WorktreeMeta,
    },
    /// Remove a worktree (and optionally delete its branch afterwards with the
    /// same `force`) → [`Msg::Removed`].
    Remove {
        key: WorktreeKey,
        name: String,
        path: PathBuf,
        force: bool,
        delete_branch: Option<String>,
    },
    /// `git worktree prune` → `Msg::OpResult { label: "prune", refresh: true }`.
    Prune,
    /// Lock (`Some(reason)`, reason may be empty) or unlock (`None`) →
    /// `Msg::OpResult { refresh: true }`.
    SetLock { path: PathBuf, lock: Option<String> },
    /// Open the configured editor in `path` (suspends the TUI if the editor
    /// runs in the terminal). Errors → `Msg::OpResult`.
    OpenEditor(PathBuf),
    /// Spawn an interactive shell in `path` with the TUI suspended; on exit
    /// the runtime sends `Msg::OpResult { label: "shell", result: Ok, refresh: true }`.
    OpenShell(PathBuf),
    /// Edit `initial` notes in the editor via a `tempfile` `.md` file (suspending the TUI)
    /// → [`Msg::NotesEdited`].
    EditNotes { key: WorktreeKey, initial: String },
    /// Open a URL with the platform opener (the `open` crate).
    OpenUrl(String),
    /// Copy text to the system clipboard via OSC 52
    /// (`crossterm::clipboard::CopyToClipboard`), which also works over SSH.
    CopyToClipboard(String),
}

/// Results and events fed back into `App::handle_msg`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Msg {
    Worktrees(Result<Vec<WorktreeInfo>, String>),
    /// `path` is echoed back so stale results for a re-used key can be ignored.
    Snapshot {
        key: WorktreeKey,
        path: PathBuf,
        result: Result<GitSnapshot, String>,
    },
    Branches(Result<Vec<String>, String>),
    Created {
        result: Result<(WorktreeKey, PathBuf), String>,
        meta: WorktreeMeta,
        branch: String,
    },
    Removed {
        key: WorktreeKey,
        name: String,
        result: Result<(), String>,
    },
    /// Generic completion of an operation; `refresh` asks for a re-list.
    OpResult {
        label: String,
        result: Result<(), String>,
        refresh: bool,
    },
    /// Notes edited externally; `Ok(text)` is the full new content.
    NotesEdited {
        key: WorktreeKey,
        result: Result<String, String>,
    },
    /// Metadata re-read from disk. The runtime sends it with every
    /// [`Effect::ListWorktrees`], so edits made outside the TUI (e.g. `wt set`
    /// in a shell opened with `t`) are picked up instead of being overwritten
    /// by the next save.
    Meta(Result<MetaFile, String>),
    /// Periodic tick (~4 Hz) with the current unix time.
    Tick {
        now: i64,
    },
    /// The terminal regained focus (good moment to refresh).
    FocusGained,
}

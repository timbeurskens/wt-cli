//! Side effects requested by the state machine and messages fed back to it.
//!
//! `App` never performs I/O. Every key press / message returns a list of
//! [`Effect`]s that the runtime executes (mostly on worker threads); results
//! come back as [`Msg`]s.

use std::path::PathBuf;

use crate::claude::{ClaudeRun, Resume};
use crate::git::{NewWorktree, WorktreeInfo};
use crate::github::{PrError, PullRequest};
use crate::merge::{CleanTarget, MergeOutcome, MergeRequest};
use crate::meta::{MetaFile, WorktreeMeta};
use crate::model::{GitSnapshot, WorktreeKey};
use crate::review::{PublishOutcome, PublishRequest, ReviewDiff};
use crate::sync::SyncOp;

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
    /// Read the Claude run of each worktree → one [`Msg::Claude`] each,
    /// echoing the epoch (see `App::claude_epoch`).
    LoadClaude(Vec<(WorktreeKey, u64)>),
    /// Look for a Claude Code session in `path` that `claude --continue`
    /// would pick up → [`Msg::ClaudeSession`].
    FindClaudeSession { key: WorktreeKey, path: PathBuf },
    /// Start a detached headless Claude run in `path` (continuing session
    /// `resume` if given) → [`Msg::ClaudeStarted`], then [`Msg::ClaudeExited`]
    /// once the process ends.
    StartClaude {
        key: WorktreeKey,
        path: PathBuf,
        prompt: String,
        resume: Option<Resume>,
    },
    /// Stop the running Claude run of `key` → [`Msg::Claude`] with the state
    /// read back afterwards (errors → `Msg::OpResult { label: "stop Claude" }`).
    StopClaude { key: WorktreeKey, epoch: u64 },
    /// Delete the record of a finished run → `Msg::Claude { result: Ok(None) }`
    /// (errors → `Msg::OpResult`).
    DismissClaude { key: WorktreeKey, epoch: u64 },
    /// Open Claude Code interactively in `path` with the TUI suspended,
    /// resuming `session` if given → `Msg::OpResult { label: "claude",
    /// refresh: true }` (silent on success, like the shell).
    OpenClaude {
        path: PathBuf,
        session: Option<String>,
    },
    /// Fetch pull requests with `gh` → [`Msg::Prs`].
    LoadPrs,
    /// Load what the worktree at `path` changed since `base` → [`Msg::Diff`].
    LoadDiff {
        key: WorktreeKey,
        path: PathBuf,
        base: Option<String>,
    },
    /// Merge `key`'s branch into the worktree `target` → [`Msg::Merged`].
    Merge {
        key: WorktreeKey,
        target: WorktreeKey,
        req: MergeRequest,
    },
    /// Commit, push and open (or reuse) a PR → [`Msg::Published`].
    Publish {
        key: WorktreeKey,
        req: PublishRequest,
    },
    /// Pull, rebase or switch branches in the worktree at `path` →
    /// [`Msg::Synced`].
    Sync {
        key: WorktreeKey,
        path: PathBuf,
        op: SyncOp,
    },
    /// Remove merged worktrees with their branches, one after the other →
    /// [`Msg::Cleaned`].
    CleanMerged(Vec<CleanTarget>),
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
    /// A Claude run (re-)read from disk: `Ok(None)` = no run. Ignored unless
    /// `epoch` is the worktree's current Claude epoch (a mutation since the
    /// read was requested makes it stale).
    Claude {
        key: WorktreeKey,
        epoch: u64,
        result: Result<Option<ClaudeRun>, String>,
    },
    /// Outcome of [`Effect::FindClaudeSession`]: whether `key`'s directory
    /// has a Claude Code session to continue.
    ClaudeSession {
        key: WorktreeKey,
        found: bool,
    },
    /// Outcome of [`Effect::StartClaude`].
    ClaudeStarted {
        key: WorktreeKey,
        result: Result<ClaudeRun, String>,
    },
    /// The Claude process started by this TUI for `key` has exited.
    ClaudeExited {
        key: WorktreeKey,
    },
    /// Outcome of [`Effect::LoadPrs`].
    Prs(Result<Vec<PullRequest>, PrError>),
    /// Outcome of [`Effect::LoadDiff`] (`path` echoed to drop stale results).
    Diff {
        key: WorktreeKey,
        path: PathBuf,
        result: Result<ReviewDiff, String>,
    },
    /// Outcome of [`Effect::Merge`].
    Merged {
        key: WorktreeKey,
        target: WorktreeKey,
        target_branch: String,
        result: Result<MergeOutcome, String>,
    },
    /// Outcome of [`Effect::Publish`].
    Published {
        key: WorktreeKey,
        result: Result<PublishOutcome, String>,
    },
    /// Outcome of [`Effect::Sync`]: on success a summary of what happened.
    Synced {
        key: WorktreeKey,
        op: SyncOp,
        result: Result<String, String>,
    },
    /// Outcome of [`Effect::CleanMerged`]: removed keys and `(name, error)`
    /// of the ones that failed.
    Cleaned {
        removed: Vec<WorktreeKey>,
        failed: Vec<(String, String)>,
    },
    /// Periodic tick (~4 Hz) with the current unix time.
    Tick {
        now: i64,
    },
    /// The terminal regained focus (good moment to refresh).
    FocusGained,
}

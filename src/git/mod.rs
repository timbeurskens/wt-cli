//! Git plumbing: a thin process runner, pure parsers for porcelain output,
//! and high-level repository operations.
//!
//! All parsing functions are pure and unit-tested against literal porcelain
//! output; all process execution goes through [`Git::run`].

mod ops;
mod runner;
mod status;
mod worktree;

pub use ops::{NewWorktree, Repo, validate_branch_name};
pub use runner::Git;
pub use status::{CommitInfo, FileChange, LOG_FORMAT, StatusSummary, parse_log, parse_status_v2};
pub use worktree::{WorktreeInfo, parse_worktree_list};

//! Per-worktree metadata (purpose, workflow state, tags, notes, …).
//!
//! Stored per repository in `$GIT_COMMON_DIR/wt/meta.toml`: shared by every
//! worktree of the repo, never committed, and removed with the repo.

mod model;
mod store;

pub use model::{MergeRecord, MetaFile, WorkState, WorktreeMeta, parse_tags};
pub use store::{load, meta_path, save};

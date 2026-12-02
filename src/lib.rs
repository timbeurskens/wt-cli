//! `wt` — a terminal UI for managing git worktrees together with their
//! purpose and workflow status.
//!
//! Layering (lower layers never depend on higher ones):
//!
//! ```text
//!  main.rs / cli.rs           entry points (TUI + scriptable subcommands)
//!  runtime.rs / worker.rs     event loop, terminal, background git jobs   (I/O)
//!  ui/*                       pure rendering of `App` into a ratatui Frame
//!  app/*                      pure state machine: keys/messages -> state + effects
//!  workspace.rs               blocking façade combining repo + config + metadata
//!  git/*, meta/*, config.rs   git plumbing, metadata store, configuration
//!  claude.rs                  detached headless Claude Code runs per worktree
//!  github.rs, merge.rs        PRs/CI via `gh`; local merges between worktrees
//!  model.rs, error.rs, fuzzy.rs, timefmt.rs, shell.rs, fsutil.rs   leaf utilities
//! ```

pub mod app;
pub mod claude;
pub mod cli;
pub mod config;
pub mod error;
pub mod fsutil;
pub mod fuzzy;
pub mod git;
pub mod github;
pub mod merge;
pub mod meta;
pub mod model;
pub mod review;
pub mod runtime;
pub mod shell;
pub mod timefmt;
pub mod tui;
pub mod ui;
pub mod worker;
pub mod workspace;

pub use error::{Error, Result};

//! Library error type. Binaries convert to `anyhow` at the boundary.

use std::path::PathBuf;

/// Convenience alias used throughout the library.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// All failures the library can produce.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// `git` exited unsuccessfully. `args` is the space-joined argument list
    /// (without the leading `git`), `stderr` is trimmed stderr output.
    #[error("git {args} failed: {stderr}")]
    Git { args: String, stderr: String },

    /// The `git` executable could not be spawned at all.
    #[error("failed to run git: {0}")]
    GitSpawn(#[source] std::io::Error),

    /// The starting directory is not inside a git repository.
    #[error("not a git repository: {}", .0.display())]
    NotARepo(PathBuf),

    /// No worktree matched a user-supplied query (CLI).
    #[error("no worktree matches '{0}'")]
    NoMatch(String),

    /// More than one worktree matched a user-supplied query (CLI).
    #[error("'{query}' is ambiguous; candidates: {}", .candidates.join(", "))]
    Ambiguous {
        query: String,
        candidates: Vec<String>,
    },

    /// Invalid user input (e.g. an empty branch name).
    #[error("{0}")]
    Invalid(String),

    #[error("I/O error on {}: {source}", .path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to parse {}: {source}", .path.display())]
    TomlDe {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },

    #[error("failed to serialize TOML: {0}")]
    TomlSer(#[from] toml::ser::Error),
}

impl Error {
    /// Helper to build an [`Error::Io`] with the offending path attached.
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

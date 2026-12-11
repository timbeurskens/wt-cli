//! Process runner for the `git` executable.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::error::{Error, Result};

/// Environment variables that would redirect git away from the directory
/// passed with `-C` (e.g. when `wt` is launched from inside a git hook).
/// They are removed so every command operates on exactly `dir`.
const REPO_OVERRIDE_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
];

/// Runs `git` commands with a fixed working directory (`git -C <dir>`).
///
/// Invariants for the implementation:
/// - Always sets `GIT_OPTIONAL_LOCKS=0` (so status refreshes never contend
///   with the user's own git commands), `LC_ALL=C` (stable messages) and
///   `GIT_TERMINAL_PROMPT=0` (never block on credential prompts).
/// - stdin is null; stdout/stderr are captured.
/// - Non-zero exit → [`crate::Error::Git`] with args joined by spaces and
///   trimmed stderr (falling back to trimmed stdout if stderr is empty).
/// - Spawn failure → [`crate::Error::GitSpawn`].
/// - stdout is decoded lossily as UTF-8 and returned *untrimmed* (callers
///   that parse `-z` output need the exact bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Git {
    dir: PathBuf,
}

impl Git {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The directory passed to `git -C`.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// A runner for another directory (e.g. a specific worktree).
    #[must_use]
    pub fn at(&self, dir: impl Into<PathBuf>) -> Self {
        Self::new(dir)
    }

    /// Run git with `args`, returning stdout on success.
    pub fn run<I, S>(&self, args: I) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let (args, output) = self.execute(args)?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(failure(&args, &output))
        }
    }

    /// Like [`Git::run`], but exit `codes` count as success too — e.g. `1`
    /// from `diff --no-index`, which means "the files differ".
    pub fn run_accepting<I, S>(&self, args: I, codes: &[i32]) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let (args, output) = self.execute(args)?;
        if output.status.success() || output.status.code().is_some_and(|c| codes.contains(&c)) {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(failure(&args, &output))
        }
    }

    /// Like [`Git::run`] but returns `Ok(None)` instead of an error when git
    /// exits non-zero (spawn failures are still errors). Useful for probes
    /// such as `rev-parse --verify`.
    pub fn try_run<I, S>(&self, args: I) -> Result<Option<String>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let (_, output) = self.execute(args)?;
        Ok(output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned()))
    }

    /// Spawn git, wait for it and capture its output. Returns the collected
    /// arguments too, for error reporting.
    fn execute<I, S>(&self, args: I) -> Result<(Vec<OsString>, Output)>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args
            .into_iter()
            .map(|a| a.as_ref().to_os_string())
            .collect();
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(&self.dir)
            .args(&args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("LC_ALL", "C")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for var in REPO_OVERRIDE_ENV {
            cmd.env_remove(var);
        }
        let output = cmd.output().map_err(Error::GitSpawn)?;
        Ok((args, output))
    }
}

/// Build the [`Error::Git`] for a failed invocation.
fn failure(args: &[OsString], output: &Output) -> Error {
    let joined = args
        .iter()
        .map(|a| a.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let message = match stderr.trim() {
        "" => String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        s => s.to_owned(),
    };
    Error::Git {
        args: joined,
        stderr: message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_returns_untrimmed_stdout() {
        let dir = tempfile::tempdir().unwrap();
        let out = Git::new(dir.path()).run(["--version"]).unwrap();
        assert!(out.starts_with("git version "));
        assert!(out.ends_with('\n'));
    }

    #[test]
    fn run_reports_args_and_stderr_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let err = Git::new(dir.path())
            .run(["rev-parse", "--git-dir"])
            .unwrap_err();
        match err {
            Error::Git { args, stderr } => {
                assert_eq!(args, "rev-parse --git-dir");
                assert!(stderr.contains("not a git repository"), "{stderr}");
                assert_eq!(stderr, stderr.trim());
            }
            other => panic!("unexpected error {other:?}"),
        }
    }

    #[test]
    fn try_run_maps_failure_to_none() {
        let dir = tempfile::tempdir().unwrap();
        let git = Git::new(dir.path());
        assert_eq!(git.try_run(["rev-parse", "--git-dir"]).unwrap(), None);
        assert!(git.try_run(["--version"]).unwrap().is_some());
    }

    #[test]
    fn run_accepting_returns_stdout_for_listed_exit_codes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), "x\n").unwrap();
        std::fs::write(dir.path().join("b"), "y\n").unwrap();
        let git = Git::new(dir.path());
        let args = ["diff", "--no-index", "--no-ext-diff", "a", "b"];
        assert!(git.run(args).is_err());
        assert!(git.run_accepting(args, &[1]).unwrap().contains("+y"));
        assert!(matches!(
            git.run_accepting(["rev-parse", "--git-dir"], &[1]),
            Err(Error::Git { .. })
        ));
    }

    #[test]
    fn missing_directory_is_a_git_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let git = Git::new(dir.path().join("does-not-exist"));
        assert!(matches!(git.run(["status"]), Err(Error::Git { .. })));
    }

    #[test]
    fn stdin_is_null_so_git_never_blocks() {
        let dir = tempfile::tempdir().unwrap();
        // `hash-object --stdin` would hang forever if stdin were inherited.
        let out = Git::new(dir.path())
            .run(["hash-object", "--stdin"])
            .unwrap();
        assert_eq!(out.trim(), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
    }

    #[test]
    fn at_changes_directory() {
        let git = Git::new("/a");
        assert_eq!(git.at("/b").dir(), Path::new("/b"));
        assert_eq!(git.dir(), Path::new("/a"));
    }
}

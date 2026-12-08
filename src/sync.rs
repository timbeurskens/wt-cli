//! Keeping a worktree's branch in step: push (publishing branches the remote
//! does not have yet), pull, rebase onto the base branch, and switching the
//! branch a worktree has checked out.
//!
//! As with [`crate::merge`], nothing is left half-done: a pull or rebase
//! that stops on conflicts is aborted and the conflicting files are
//! reported, so the worktree is exactly as it was.

use std::path::Path;

use crate::git::{Git, Repo, validate_branch_name};
use crate::merge::{conflicted_files, file_list};

/// A git operation on one worktree, started from the TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncOp {
    /// Push the checked-out branch, see [`push`].
    Push,
    /// `git pull` from the branch's upstream (honouring `pull.rebase`).
    Pull,
    /// Rebase the checked-out branch onto `onto`, fetching it first when it
    /// is a remote-tracking branch.
    Rebase { onto: String },
    /// Check out `branch`: an existing local branch, else a new one tracking
    /// the remote branch of that name, else a new branch at HEAD.
    Switch { branch: String },
}

impl SyncOp {
    /// What the operation is called in messages, e.g. `"pull"`.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Push => "push",
            Self::Pull => "pull",
            Self::Rebase { .. } => "rebase",
            Self::Switch { .. } => "branch switch",
        }
    }
}

/// Run `op` in the worktree at `path`; on success a short summary of what
/// happened (e.g. `pulled 3 new commits`).
pub fn run(repo: &Repo, path: &Path, op: &SyncOp) -> Result<String, String> {
    let git = repo.git.at(path);
    match op {
        SyncOp::Push => push_current(&git),
        SyncOp::Pull => pull(repo, &git, path),
        SyncOp::Rebase { onto } => rebase(repo, &git, path, onto),
        SyncOp::Switch { branch } => switch(repo, &git, branch),
    }
}

/// Push `branch` of the worktree of `git` with
/// `git push --set-upstream <remote> <branch>`, which also publishes a
/// branch the remote does not have yet.
///
/// When the branch already tracks a branch of the same name, it goes to
/// that branch's remote instead of `remote` (e.g. a fork). An upstream with
/// another name — typically the branch it was started from, `origin/main` —
/// is not pushed to: the branch is published under its own name instead.
///
/// When the remote rejects the push because the tracked branch's history
/// was rewritten (a rebase), it is retried with
/// `--force-with-lease --force-if-includes`, which still refuses to drop
/// commits pushed by someone else. Returns whether it had to force.
pub fn push(git: &Git, remote: &str, branch: &str) -> crate::Result<bool> {
    let tracked = tracked_remote(git, branch);
    let target = tracked.as_deref().unwrap_or(remote);
    match git.run(["push", "--quiet", "--set-upstream", target, branch]) {
        Ok(_) => Ok(false),
        Err(e) if tracked.is_some() && e.to_string().contains("[rejected]") => {
            git.run([
                "push",
                "--quiet",
                "--set-upstream",
                "--force-with-lease",
                "--force-if-includes",
                target,
                branch,
            ])?;
            Ok(true)
        }
        Err(e) => Err(e),
    }
}

/// `origin` if present, else the first remote in `listing` (the output
/// of `git remote`).
pub fn default_remote(listing: &str) -> Option<String> {
    let remotes: Vec<&str> = listing
        .lines()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .collect();
    remotes
        .iter()
        .find(|r| **r == "origin")
        .or_else(|| remotes.first())
        .map(|r| (*r).to_owned())
}

/// Push the checked-out branch (see [`push`]) to the remote it tracks, else
/// to [`default_remote`]; nothing is pushed when its own upstream already
/// has every commit.
fn push_current(git: &Git) -> Result<String, String> {
    let err = |e: crate::Error| e.to_string();
    let branch = git
        .run(["branch", "--show-current"])
        .map_err(err)?
        .trim()
        .to_owned();
    if branch.is_empty() {
        return Err("HEAD is detached — switch to a branch first".to_owned());
    }
    let remote = default_remote(&git.run(["remote"]).map_err(err)?)
        .ok_or("this repository has no remote to push to")?;
    let tracked = tracked_remote(git, &branch);
    // An upstream deleted on the remote and pruned no longer resolves:
    // `push` publishes the branch again, so report it as unpublished.
    let ahead = tracked
        .as_ref()
        .and_then(|_| count(git, "@{upstream}..HEAD").ok());
    if ahead == Some(0) {
        return Ok("already up to date".to_owned());
    }
    let target = tracked.unwrap_or(remote);
    let forced = push(git, &target, &branch).map_err(err)?;
    Ok(match ahead {
        _ if forced => format!(
            "force-pushed {branch} to {target} with --force-with-lease (its history was rewritten)"
        ),
        Some(n) => format!("pushed {n} commit{} to {target}/{branch}", plural(n)),
        None => format!("published {branch} to {target}"),
    })
}

/// The remote whose branch of the same name `branch` tracks, if any.
fn tracked_remote(git: &Git, branch: &str) -> Option<String> {
    let config = |key: String| {
        git.try_run(["config", "--get", &key])
            .ok()
            .flatten()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    let merge = config(format!("branch.{branch}.merge"))?;
    if merge != format!("refs/heads/{branch}") {
        return None;
    }
    // `.` is the local repository, not a remote.
    config(format!("branch.{branch}.remote")).filter(|r| r != ".")
}

fn pull(repo: &Repo, git: &Git, path: &Path) -> Result<String, String> {
    refuse_unfinished(repo, git, path)?;
    let before = head(git)?;
    if let Err(e) = git.run(["pull", "--quiet", "--no-edit"]) {
        return Err(abort(git, path, "pull", &e));
    }
    if head(git)? == before {
        return Ok("already up to date".to_owned());
    }
    // What arrived from upstream, without the merge commit a pull may
    // create or the local commits a rebasing pull rewrites.
    let n = count(git, &format!("{before}..@{{upstream}}"))?;
    Ok(format!("pulled {n} new commit{}", plural(n)))
}

fn rebase(repo: &Repo, git: &Git, path: &Path, onto: &str) -> Result<String, String> {
    refuse_unfinished(repo, git, path)?;
    if repo
        .status(path)
        .map_err(|e| e.to_string())?
        .has_tracked_changes()
    {
        return Err("there are uncommitted changes — commit or stash them first".to_owned());
    }
    if let Some((remote, branch)) = remote_branch(git, onto) {
        // Offline, the rebase still goes onto the last fetched state.
        let _ = git.run(["fetch", "--quiet", &remote, &branch]);
    }
    let behind = count(git, &format!("HEAD..{onto}"))?;
    if behind == 0 {
        return Ok(format!("already up to date with {onto}"));
    }
    if let Err(e) = git.run(["rebase", "--quiet", onto]) {
        return Err(abort(git, path, "rebase", &e));
    }
    Ok(format!(
        "rebased onto {onto} ({behind} new commit{} there)",
        plural(behind)
    ))
}

fn switch(repo: &Repo, git: &Git, branch: &str) -> Result<String, String> {
    if repo.branch_exists(branch).map_err(|e| e.to_string())? {
        git.run(["switch", "--quiet", branch])
            .map_err(|e| e.to_string())?;
        return Ok(format!("switched to {branch}"));
    }
    // A remote-tracking branch typed as such (`origin/foo`): its local branch.
    if let Some((_, local)) = remote_branch(git, branch) {
        if repo.branch_exists(&local).map_err(|e| e.to_string())? {
            git.run(["switch", "--quiet", &local])
                .map_err(|e| e.to_string())?;
            return Ok(format!("switched to {local}"));
        }
        git.run(["switch", "--quiet", "--track", branch])
            .map_err(|e| e.to_string())?;
        return Ok(format!("created {local} tracking {branch}"));
    }
    if let Some(tracking) = remote_tracking(git, branch) {
        git.run(["switch", "--quiet", "--track", &tracking])
            .map_err(|e| e.to_string())?;
        return Ok(format!("created {branch} tracking {tracking}"));
    }
    validate_branch_name(branch)?;
    git.run(["switch", "--quiet", "--create", branch])
        .map_err(|e| e.to_string())?;
    Ok(format!("created branch {branch}"))
}

/// Refuse to start while git is in the middle of something, so that a
/// failure is never confused with (and aborts) the user's own operation.
fn refuse_unfinished(repo: &Repo, git: &Git, path: &Path) -> Result<(), String> {
    if let Some(op) = in_progress(git, path) {
        return Err(format!("a {op} is in progress — finish or abort it first"));
    }
    if repo.status(path).map_err(|e| e.to_string())?.conflicted > 0 {
        return Err("there are unresolved conflicts".to_owned());
    }
    Ok(())
}

/// The merge or rebase git has in progress in the worktree, if any.
fn in_progress(git: &Git, path: &Path) -> Option<&'static str> {
    [
        ("rebase-merge", "rebase"),
        ("rebase-apply", "rebase"),
        ("MERGE_HEAD", "merge"),
        ("CHERRY_PICK_HEAD", "cherry-pick"),
    ]
    .into_iter()
    .find(|(file, _)| {
        git.run(["rev-parse", "--git-path", file])
            .is_ok_and(|out| path.join(out.trim_end()).exists())
    })
    .map(|(_, op)| op)
}

/// After a failed pull or rebase: abort what it left in progress (nothing
/// was in progress before, see [`refuse_unfinished`]) and describe why.
fn abort(git: &Git, path: &Path, what: &str, error: &crate::Error) -> String {
    let files = conflicted_files(git);
    match in_progress(git, path) {
        Some("rebase") => drop(git.run(["rebase", "--abort"])),
        Some("merge") => drop(git.run(["merge", "--abort"])),
        _ => {}
    }
    if files.is_empty() {
        error.to_string()
    } else {
        format!(
            "{what} conflicts in {} — {what} aborted, nothing changed",
            file_list(&files)
        )
    }
}

/// `(remote, branch)` when `refname` is a remote-tracking branch such as
/// `origin/main` (remote names may contain slashes).
fn remote_branch(git: &Git, refname: &str) -> Option<(String, String)> {
    let full = git
        .run(["rev-parse", "--symbolic-full-name", refname])
        .ok()?;
    let rest = full.trim_end().strip_prefix("refs/remotes/")?;
    remotes(git).into_iter().find_map(|remote| {
        let branch = rest.strip_prefix(&format!("{remote}/"))?;
        Some((remote, branch.to_owned()))
    })
}

/// `<remote>/<branch>` of a remote-tracking branch named `branch`,
/// preferring `origin`.
fn remote_tracking(git: &Git, branch: &str) -> Option<String> {
    let mut remotes = remotes(git);
    remotes.sort_by_key(|r| r != "origin");
    remotes
        .into_iter()
        .map(|remote| format!("{remote}/{branch}"))
        .find(|tracking| {
            let refname = format!("refs/remotes/{tracking}");
            git.try_run(["show-ref", "--verify", "--quiet", &refname])
                .is_ok_and(|found| found.is_some())
        })
}

fn remotes(git: &Git) -> Vec<String> {
    git.run(["remote"])
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(str::to_owned)
        .collect()
}

fn head(git: &Git) -> Result<String, String> {
    git.run(["rev-parse", "--verify", "HEAD"])
        .map(|out| out.trim().to_owned())
        .map_err(|e| e.to_string())
}

fn count(git: &Git, range: &str) -> Result<usize, String> {
    let out = git
        .run(["rev-list", "--count", range])
        .map_err(|e| e.to_string())?;
    Ok(out.trim().parse().unwrap_or(0))
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::process::Command;

    use super::*;
    use crate::git::NewWorktree;
    use crate::testutil::git;

    fn commit(dir: &Path, file: &str, text: &str) {
        std::fs::write(dir.join(file), text).unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-q", "-m", &format!("edit {file}")]);
    }

    /// A bare `origin` with `main`, a clone of it (`repo`, the main
    /// worktree) and a linked worktree on `feat` started from `origin/main`
    /// — so it tracks `origin/main`, as worktrees created from the default
    /// base do.
    fn setup() -> (tempfile::TempDir, Repo, PathBuf, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let seed = base.join("seed");
        std::fs::create_dir(&seed).unwrap();
        git(&seed, &["init", "-q"]);
        commit(&seed, "a.txt", "one\ntwo\n");
        let origin = base.join("origin.git");
        git(
            &base,
            &[
                "clone",
                "-q",
                "--bare",
                seed.to_str().unwrap(),
                origin.to_str().unwrap(),
            ],
        );
        git(&base, &["clone", "-q", origin.to_str().unwrap(), "repo"]);
        let root = base.join("repo");
        for (k, v) in [
            ("user.name", "t"),
            ("user.email", "t@t"),
            ("commit.gpgsign", "false"),
        ] {
            git(&root, &["config", k, v]);
        }
        let repo = Repo::discover(&root).unwrap();
        let feat = base.join("feat");
        repo.add_worktree(&NewWorktree {
            path: feat.clone(),
            branch: "feat".into(),
            create_branch: true,
            base: Some("origin/main".into()),
        })
        .unwrap();
        (tmp, repo, root, feat, seed)
    }

    fn upstream(dir: &Path) -> Option<String> {
        Command::new("git")
            .args(["-C", dir.to_str().unwrap()])
            .args(["rev-parse", "--abbrev-ref", "@{upstream}"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
    }

    fn remote_has(origin: &Path, branch: &str) -> bool {
        Command::new("git")
            .args(["--git-dir", origin.to_str().unwrap()])
            .args([
                "rev-parse",
                "--verify",
                "-q",
                &format!("refs/heads/{branch}"),
            ])
            .output()
            .unwrap()
            .status
            .success()
    }

    /// Clone of `origin.git` next to the repository, for "someone else".
    fn other_clone(root: &Path) -> PathBuf {
        let base = root.parent().unwrap();
        let other = base.join("other");
        if !other.exists() {
            git(base, &["clone", "-q", "origin.git", "other"]);
        }
        other
    }

    #[test]
    fn push_publishes_a_branch_that_tracks_another_one() {
        let (tmp, repo, _root, feat, _) = setup();
        let base = tmp.path().canonicalize().unwrap();
        let origin = base.join("origin.git");
        commit(&feat, "b.txt", "b\n");
        assert_eq!(upstream(&feat).as_deref(), Some("origin/main"));
        let wt = repo.git.at(&feat);
        let remote_main = || git(&base, &["--git-dir", "origin.git", "rev-parse", "main"]);
        let main_before = remote_main();

        assert!(!push(&wt, "origin", "feat").unwrap());
        assert!(remote_has(&origin, "feat"));
        assert_eq!(upstream(&feat).as_deref(), Some("origin/feat"));
        assert_eq!(remote_main(), main_before, "main untouched");

        // Tracking its own remote branch.
        commit(&feat, "c.txt", "c\n");
        assert!(!push(&wt, "origin", "feat").unwrap());
        assert_eq!(
            git(&feat, &["rev-parse", "HEAD"]),
            git(&feat, &["rev-parse", "origin/feat"])
        );

        // The remote branch was deleted (e.g. after its PR merged): published again.
        git(&base, &["--git-dir", "origin.git", "branch", "-D", "feat"]);
        assert!(!push(&wt, "origin", "feat").unwrap());
        assert!(remote_has(&origin, "feat"));
    }

    #[test]
    fn push_goes_to_the_remote_the_branch_tracks() {
        let (tmp, repo, root, feat, _) = setup();
        let base = tmp.path().canonicalize().unwrap();
        git(&base, &["clone", "-q", "--bare", "origin.git", "fork.git"]);
        git(
            &root,
            &[
                "remote",
                "add",
                "fork",
                base.join("fork.git").to_str().unwrap(),
            ],
        );
        commit(&feat, "b.txt", "b\n");
        git(&feat, &["push", "-q", "--set-upstream", "fork", "feat"]);
        commit(&feat, "c.txt", "c\n");

        assert!(!push(&repo.git.at(&feat), "origin", "feat").unwrap());
        assert_eq!(upstream(&feat).as_deref(), Some("fork/feat"));
        assert!(!remote_has(&base.join("origin.git"), "feat"));
        assert_eq!(
            git(&base, &["--git-dir", "fork.git", "rev-parse", "feat"]),
            git(&feat, &["rev-parse", "HEAD"])
        );
    }

    #[test]
    fn push_after_a_rebase_forces_with_lease_but_keeps_others_commits() {
        let (tmp, repo, root, feat, _) = setup();
        let base = tmp.path().canonicalize().unwrap();
        let wt = repo.git.at(&feat);
        commit(&feat, "b.txt", "b\n");
        push(&wt, "origin", "feat").unwrap();
        // main moves on and feat is rebased onto it: its history is rewritten.
        let other = other_clone(&root);
        commit(&other, "x.txt", "x\n");
        git(&other, &["push", "-q"]);
        let onto = SyncOp::Rebase {
            onto: "origin/main".into(),
        };
        run(&repo, &feat, &onto).unwrap();

        assert!(push(&wt, "origin", "feat").unwrap(), "forced");
        let remote_feat = || git(&base, &["--git-dir", "origin.git", "rev-parse", "feat"]);
        assert_eq!(remote_feat(), git(&feat, &["rev-parse", "HEAD"]));

        // Someone else pushes to feat; we fetch it but rewrite without it.
        git(&other, &["fetch", "-q"]);
        git(&other, &["switch", "-q", "feat"]);
        commit(&other, "theirs.txt", "theirs\n");
        git(&other, &["push", "-q"]);
        git(&feat, &["fetch", "-q"]);
        git(&feat, &["commit", "-q", "--amend", "-m", "rewritten"]);
        let theirs = remote_feat();
        assert!(push(&wt, "origin", "feat").is_err());
        assert_eq!(remote_feat(), theirs, "their commit survives");
    }

    #[test]
    fn default_remote_prefers_origin() {
        assert_eq!(default_remote(""), None);
        assert_eq!(
            default_remote("upstream\norigin\n").as_deref(),
            Some("origin")
        );
        assert_eq!(default_remote("fork\n").as_deref(), Some("fork"));
    }

    #[test]
    fn push_op_publishes_then_pushes_then_reports_up_to_date() {
        let (tmp, repo, _root, feat, _) = setup();
        let base = tmp.path().canonicalize().unwrap();
        let remote_main = || git(&base, &["--git-dir", "origin.git", "rev-parse", "main"]);
        let main_before = remote_main();
        commit(&feat, "b.txt", "b\n");
        assert_eq!(
            run(&repo, &feat, &SyncOp::Push).unwrap(),
            "published feat to origin"
        );
        assert!(remote_has(&base.join("origin.git"), "feat"));
        assert_eq!(remote_main(), main_before, "main untouched");

        commit(&feat, "c.txt", "c\n");
        commit(&feat, "d.txt", "d\n");
        assert_eq!(
            run(&repo, &feat, &SyncOp::Push).unwrap(),
            "pushed 2 commits to origin/feat"
        );
        assert_eq!(
            run(&repo, &feat, &SyncOp::Push).unwrap(),
            "already up to date"
        );
    }

    #[test]
    fn push_op_republishes_a_branch_whose_upstream_is_gone() {
        let (tmp, repo, _root, feat, _) = setup();
        let base = tmp.path().canonicalize().unwrap();
        commit(&feat, "b.txt", "b\n");
        run(&repo, &feat, &SyncOp::Push).unwrap();
        // Deleted on merge, then pruned locally: `@{upstream}` is gone.
        git(&base, &["--git-dir", "origin.git", "branch", "-D", "feat"]);
        git(&feat, &["fetch", "-q", "--prune"]);
        commit(&feat, "c.txt", "c\n");
        assert_eq!(
            run(&repo, &feat, &SyncOp::Push).unwrap(),
            "published feat to origin"
        );
        assert!(remote_has(&base.join("origin.git"), "feat"));
    }

    #[test]
    fn push_op_after_a_rebase_says_it_forced() {
        let (_tmp, repo, root, feat, _) = setup();
        commit(&feat, "b.txt", "b\n");
        run(&repo, &feat, &SyncOp::Push).unwrap();
        let other = other_clone(&root);
        commit(&other, "x.txt", "x\n");
        git(&other, &["push", "-q"]);
        let onto = SyncOp::Rebase {
            onto: "origin/main".into(),
        };
        run(&repo, &feat, &onto).unwrap();

        assert_eq!(
            run(&repo, &feat, &SyncOp::Push).unwrap(),
            "force-pushed feat to origin with --force-with-lease (its history was rewritten)"
        );
    }

    #[test]
    fn push_op_refuses_detached_head_and_missing_remote() {
        let (_tmp, repo, root, feat, _) = setup();
        git(&feat, &["checkout", "-q", "--detach"]);
        assert_eq!(
            run(&repo, &feat, &SyncOp::Push).unwrap_err(),
            "HEAD is detached — switch to a branch first"
        );
        git(&feat, &["checkout", "-q", "feat"]);
        git(&root, &["remote", "remove", "origin"]);
        assert_eq!(
            run(&repo, &feat, &SyncOp::Push).unwrap_err(),
            "this repository has no remote to push to"
        );
    }

    #[test]
    fn pull_fast_forwards_and_reports_up_to_date() {
        let (_tmp, repo, root, _feat, _) = setup();
        assert_eq!(
            run(&repo, &root, &SyncOp::Pull).unwrap(),
            "already up to date"
        );
        // Someone else pushes two commits to main.
        let other = other_clone(&root);
        commit(&other, "x.txt", "x\n");
        commit(&other, "y.txt", "y\n");
        git(&other, &["push", "-q"]);

        assert_eq!(
            run(&repo, &root, &SyncOp::Pull).unwrap(),
            "pulled 2 new commits"
        );
        assert!(root.join("y.txt").exists());

        // Diverged: the merge commit the pull creates is not counted.
        git(&root, &["config", "pull.rebase", "false"]);
        commit(&root, "local.txt", "l\n");
        commit(&other, "z.txt", "z\n");
        git(&other, &["push", "-q"]);
        assert_eq!(
            run(&repo, &root, &SyncOp::Pull).unwrap(),
            "pulled 1 new commit"
        );
        assert!(root.join("z.txt").exists() && root.join("local.txt").exists());
    }

    #[test]
    fn rebase_replays_onto_the_fetched_base() {
        let (_tmp, repo, root, feat, _) = setup();
        commit(&feat, "b.txt", "b\n");
        let onto = SyncOp::Rebase {
            onto: "origin/main".into(),
        };
        assert_eq!(
            run(&repo, &feat, &onto).unwrap(),
            "already up to date with origin/main"
        );
        // main moves on in origin; the rebase fetches it first.
        let other = other_clone(&root);
        commit(&other, "x.txt", "x\n");
        git(&other, &["push", "-q"]);

        assert_eq!(
            run(&repo, &feat, &onto).unwrap(),
            "rebased onto origin/main (1 new commit there)"
        );
        assert!(feat.join("x.txt").exists() && feat.join("b.txt").exists());

        std::fs::write(feat.join("a.txt"), "dirty\n").unwrap();
        let err = run(&repo, &feat, &onto).unwrap_err();
        assert!(err.contains("uncommitted changes"), "{err}");
    }

    #[test]
    fn conflicting_rebase_is_aborted() {
        let (_tmp, repo, root, feat, _) = setup();
        commit(&feat, "a.txt", "feat\n");
        commit(&root, "a.txt", "main\n");
        let before = git(&feat, &["rev-parse", "HEAD"]);

        let err = run(
            &repo,
            &feat,
            &SyncOp::Rebase {
                onto: "main".into(),
            },
        )
        .unwrap_err();
        assert_eq!(
            err,
            "rebase conflicts in a.txt — rebase aborted, nothing changed"
        );
        assert_eq!(git(&feat, &["rev-parse", "HEAD"]), before);
        assert_eq!(in_progress(&repo.git.at(&feat), &feat), None);
        assert!(repo.status(&feat).unwrap().is_clean());
    }

    #[test]
    fn switch_to_local_remote_or_new_branch() {
        let (_tmp, repo, root, feat, seed) = setup();
        git(&root, &["branch", "topic"]);
        let to = |branch: &str| SyncOp::Switch {
            branch: branch.into(),
        };
        assert_eq!(
            run(&repo, &feat, &to("topic")).unwrap(),
            "switched to topic"
        );
        assert_eq!(git(&feat, &["branch", "--show-current"]), "topic\n");

        // Only on the remote: a local branch tracking it.
        git(&seed, &["branch", "remote-only"]);
        let origin = root.parent().unwrap().join("origin.git");
        git(
            &seed,
            &["push", "-q", origin.to_str().unwrap(), "remote-only"],
        );
        git(&root, &["fetch", "-q"]);
        assert_eq!(
            run(&repo, &feat, &to("remote-only")).unwrap(),
            "created remote-only tracking origin/remote-only"
        );
        assert_eq!(upstream(&feat).as_deref(), Some("origin/remote-only"));

        assert_eq!(
            run(&repo, &feat, &to("brand-new")).unwrap(),
            "created branch brand-new"
        );

        // Typed as a remote branch: its local branch, created if needed.
        git(&seed, &["branch", "remote-two"]);
        git(
            &seed,
            &["push", "-q", origin.to_str().unwrap(), "remote-two"],
        );
        git(&root, &["fetch", "-q"]);
        assert_eq!(
            run(&repo, &feat, &to("origin/remote-two")).unwrap(),
            "created remote-two tracking origin/remote-two"
        );
        assert_eq!(git(&feat, &["branch", "--show-current"]), "remote-two\n");
        assert_eq!(
            run(&repo, &feat, &to("origin/remote-only")).unwrap(),
            "switched to remote-only"
        );
        assert!(!repo.branch_exists("origin/remote-two").unwrap());
        let err = run(&repo, &feat, &to("main")).unwrap_err();
        assert!(
            err.contains("main"),
            "checked out in the main worktree: {err}"
        );
        assert!(run(&repo, &feat, &to("bad name")).is_err());
    }
}

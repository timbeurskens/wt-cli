//! Background execution of git-bound [`Effect`]s.
//!
//! Each job runs on the rayon thread pool and reports back with one or more
//! [`Msg`]s over a [`std::sync::mpsc::Sender`]. The job functions themselves
//! are plain blocking functions returning a [`Msg`], so they can be tested
//! (and reused) without threads.

use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::Arc;
use std::sync::mpsc::Sender;

use crate::app::{Effect, Msg};
use crate::claude::{self, StartRequest};
use crate::compose::Writer;
use crate::config::Config;
use crate::git::{NewWorktree, Repo};
use crate::merge::{self, CleanTarget, MergeRequest};
use crate::meta::WorktreeMeta;
use crate::model::{GitSnapshot, WorktreeKey};
use crate::review::{self, PublishRequest};
use crate::sync::{self, SyncOp};
use crate::{timefmt, workspace};

/// Dispatches background effects onto the rayon pool.
#[derive(Debug, Clone)]
pub struct Worker {
    repo: Arc<Repo>,
    recent_commits: usize,
    /// Claude command (program + args), see [`Config::claude_argv`].
    claude_command: Arc<[String]>,
    /// Shell command run when a Claude run ends, see [`Config::notify`].
    notify: Option<Arc<str>>,
    /// Writes commit messages and PRs in the configured style.
    writer: Arc<Writer>,
    /// Base branch snapshots count commits against.
    base: Option<Arc<str>>,
    tx: Sender<Msg>,
}

impl Worker {
    /// A worker for `repo` configured by `config` (recent commits per
    /// snapshot, Claude command), comparing worktrees with the base branch
    /// `base`, that reports results on `tx`.
    pub fn new(repo: Repo, config: &Config, base: Option<&str>, tx: Sender<Msg>) -> Self {
        Self {
            repo: Arc::new(repo),
            recent_commits: config.recent_commits,
            claude_command: config.claude_argv().into(),
            notify: config.notify().map(Arc::from),
            writer: Arc::new(Writer::new(config)),
            base: base.map(Arc::from),
            tx,
        }
    }

    /// True for effects this worker executes; the others (UI/terminal bound)
    /// must be handled by the runtime on the main thread.
    pub fn handles(effect: &Effect) -> bool {
        matches!(
            effect,
            Effect::ListWorktrees
                | Effect::LoadSnapshots(_)
                | Effect::LoadBranches
                | Effect::Create { .. }
                | Effect::Remove { .. }
                | Effect::Prune
                | Effect::SetLock { .. }
                | Effect::LoadClaude(_)
                | Effect::FindClaudeSession { .. }
                | Effect::StartClaude { .. }
                | Effect::StopClaude { .. }
                | Effect::DismissClaude { .. }
                | Effect::LoadPrs
                | Effect::LoadDiff { .. }
                | Effect::Merge { .. }
                | Effect::Publish { .. }
                | Effect::Sync { .. }
                | Effect::CleanMerged(_)
        )
    }

    /// Run `effect` in the background. Returns the effect back unchanged if
    /// it is not a background job (see [`Worker::handles`]).
    pub fn spawn(&self, effect: Effect) -> Option<Effect> {
        match effect {
            Effect::LoadSnapshots(targets) => {
                // One job per worktree so a slow status never delays the others.
                for (key, path) in targets {
                    let n = self.recent_commits;
                    let base = self.base.clone();
                    self.spawn_job(move |repo| load_snapshot(repo, key, path, n, base.as_deref()));
                }
            }
            Effect::ListWorktrees => self.spawn_job(list_worktrees),
            Effect::LoadBranches => self.spawn_job(load_branches),
            Effect::Create { req, meta } => self.spawn_job(move |repo| create(repo, &req, meta)),
            Effect::Remove {
                key,
                name,
                path,
                force,
                delete_branch,
            } => self.spawn_job(move |repo| {
                remove(repo, key, name, &path, force, delete_branch.as_deref())
            }),
            Effect::Prune => self.spawn_job(prune),
            Effect::SetLock { path, lock } => {
                self.spawn_job(move |repo| set_lock(repo, &path, lock.as_deref()));
            }
            Effect::LoadClaude(targets) => {
                for (key, epoch) in targets {
                    self.spawn_job(move |repo| load_claude(repo, key, epoch));
                }
            }
            Effect::FindClaudeSession { key, path } => {
                self.spawn_job(move |_| Msg::ClaudeSession {
                    key,
                    found: claude::has_session(&path),
                });
            }
            Effect::StartClaude {
                key,
                path,
                prompt,
                resume,
            } => {
                let command = Arc::clone(&self.claude_command);
                let notify = self.notify.clone();
                let tx = self.tx.clone();
                self.spawn_job(move |repo| {
                    let req = StartRequest {
                        worktree: &path,
                        prompt: &prompt,
                        resume: resume.as_ref(),
                        command: &command,
                        notify: notify.as_deref(),
                        now: timefmt::now(),
                    };
                    start_claude(repo, key, &req, tx)
                });
            }
            Effect::StopClaude { key, epoch } => {
                self.spawn_job(move |repo| stop_claude(repo, key, epoch));
            }
            Effect::DismissClaude { key, epoch } => {
                self.spawn_job(move |repo| dismiss_claude(repo, key, epoch));
            }
            Effect::LoadPrs => self.spawn_job(load_prs),
            Effect::LoadDiff { key, path, base } => {
                self.spawn_job(move |repo| load_diff(repo, key, path, base.as_deref()));
            }
            Effect::Merge { key, target, req } => {
                let writer = Arc::clone(&self.writer);
                self.spawn_job(move |repo| merge_into(repo, key, target, &req, &writer));
            }
            Effect::Publish { key, req } => {
                let writer = Arc::clone(&self.writer);
                self.spawn_job(move |repo| publish(repo, key, &req, &writer));
            }
            Effect::Sync { key, path, op } => {
                self.spawn_job(move |repo| sync(repo, key, &path, op));
            }
            Effect::CleanMerged(targets) => {
                self.spawn_job(move |repo| clean_merged(repo, &targets));
            }
            other => return Some(other),
        }
        None
    }

    fn spawn_job<F>(&self, job: F)
    where
        F: FnOnce(&Repo) -> Msg + Send + 'static,
    {
        let repo = Arc::clone(&self.repo);
        let tx = self.tx.clone();
        rayon::spawn(move || {
            // The receiver is gone only when the UI is shutting down, in
            // which case the result is irrelevant.
            let _ = tx.send(job(&repo));
        });
    }
}

fn err_string(e: &impl std::fmt::Display) -> String {
    e.to_string()
}

/// `Effect::ListWorktrees` → `Msg::Worktrees`.
pub fn list_worktrees(repo: &Repo) -> Msg {
    Msg::Worktrees(repo.list_worktrees().map_err(|e| err_string(&e)))
}

/// Status, recent commits and commits ahead of `base` of one worktree →
/// `Msg::Snapshot` (path echoed).
pub fn load_snapshot(
    repo: &Repo,
    key: WorktreeKey,
    path: PathBuf,
    commits: usize,
    base: Option<&str>,
) -> Msg {
    let result = snapshot(repo, &path, commits, base).map_err(|e| err_string(&e));
    Msg::Snapshot { key, path, result }
}

fn snapshot(
    repo: &Repo,
    path: &Path,
    commits: usize,
    base: Option<&str>,
) -> crate::Result<GitSnapshot> {
    let status = repo.status(path)?;
    let commits = repo.recent_commits(path, commits)?;
    let ahead_of_base = match base {
        Some(base) => repo.commits_ahead(path, base)?,
        None => None,
    };
    Ok(GitSnapshot {
        status,
        commits,
        ahead_of_base,
    })
}

/// `Effect::LoadBranches` → `Msg::Branches`.
pub fn load_branches(repo: &Repo) -> Msg {
    Msg::Branches(repo.local_branches().map_err(|e| err_string(&e)))
}

/// Create the worktree, then find its key by re-listing → `Msg::Created`.
pub fn create(repo: &Repo, req: &NewWorktree, meta: WorktreeMeta) -> Msg {
    let result = create_and_locate(repo, req).map_err(|e| err_string(&e));
    Msg::Created {
        result,
        meta,
        branch: req.branch.clone(),
    }
}

/// Add the worktree described by `req` and return its key and the path as
/// reported by git. Shared with the CLI.
pub fn create_and_locate(repo: &Repo, req: &NewWorktree) -> crate::Result<(WorktreeKey, PathBuf)> {
    repo.add_worktree(req)?;
    let listed = repo.list_worktrees()?;
    workspace::key_for_path(&listed, &req.path)
        .map(|w| (w.key.clone(), w.path.clone()))
        .ok_or_else(|| {
            crate::Error::Invalid(format!(
                "worktree created at {} but git does not list it",
                req.path.display()
            ))
        })
}

/// Remove the worktree and optionally its branch → `Msg::Removed`.
pub fn remove(
    repo: &Repo,
    key: WorktreeKey,
    name: String,
    path: &Path,
    force: bool,
    delete_branch: Option<&str>,
) -> Msg {
    let result = remove_worktree_and_branch(repo, &key, path, force, delete_branch);
    Msg::Removed { key, name, result }
}

/// Remove a worktree, then delete `branch` (same `force`). If the worktree
/// was removed but the branch could not be deleted, the error says so.
/// A Claude run in progress there is stopped first (it would keep writing
/// into the removed directory); its record goes with the worktree.
pub fn remove_worktree_and_branch(
    repo: &Repo,
    key: &WorktreeKey,
    path: &Path,
    force: bool,
    branch: Option<&str>,
) -> Result<(), String> {
    let run_dir = claude::run_dir(&repo.common_dir, key);
    // Best effort: removal proceeds (and fails on its own) either way.
    let _ = claude::stop(&run_dir);
    repo.remove_worktree(path, force)
        .map_err(|e| err_string(&e))?;
    // The record is only bookkeeping; a leftover is dropped by `prune`.
    let _ = claude::discard(&run_dir);
    if let Some(branch) = branch {
        repo.delete_branch(branch, force)
            .map_err(|e| format!("worktree removed, but deleting branch '{branch}' failed: {e}"))?;
    }
    Ok(())
}

/// `git worktree prune`, then discard Claude runs of worktrees that no
/// longer exist → `Msg::OpResult { label: "prune", refresh: true }`.
pub fn prune(repo: &Repo) -> Msg {
    Msg::OpResult {
        label: "prune".into(),
        result: prune_all(repo).map(drop).map_err(|e| err_string(&e)),
        refresh: true,
    }
}

/// `git worktree prune` plus [`claude::retain_live`] against the remaining
/// worktrees; returns their keys and the number of Claude runs discarded.
/// Shared with the CLI.
pub fn prune_all(repo: &Repo) -> crate::Result<(Vec<WorktreeKey>, usize)> {
    repo.prune()?;
    // Everything git still lists survives (e.g. locked worktrees, which
    // `git worktree prune` keeps).
    let live: Vec<WorktreeKey> = repo.list_worktrees()?.into_iter().map(|w| w.key).collect();
    let runs = claude::retain_live(&repo.common_dir, &live)?;
    Ok((live, runs))
}

/// Read the Claude run of `key` → `Msg::Claude` (epoch echoed).
pub fn load_claude(repo: &Repo, key: WorktreeKey, epoch: u64) -> Msg {
    let result = claude::read(&claude::run_dir(&repo.common_dir, &key)).map_err(|e| err_string(&e));
    Msg::Claude { key, epoch, result }
}

/// Start a detached Claude run → `Msg::ClaudeStarted`, then (via
/// [`wait_for_exit`] on `tx`) `Msg::ClaudeExited` once it ends.
pub fn start_claude(repo: &Repo, key: WorktreeKey, req: &StartRequest<'_>, tx: Sender<Msg>) -> Msg {
    let dir = claude::run_dir(&repo.common_dir, &key);
    let result = claude::start(&dir, req)
        .map(|(run, child)| {
            wait_for_exit(child, key.clone(), tx);
            run
        })
        .map_err(|e| err_string(&e));
    Msg::ClaudeStarted { key, result }
}

/// Reap `child` on a dedicated thread (no zombie is left behind) and report
/// `Msg::ClaudeExited` when it ends. If the TUI exits first the thread dies
/// with it and the run carries on detached.
fn wait_for_exit(mut child: Child, key: WorktreeKey, tx: Sender<Msg>) {
    std::thread::spawn(move || {
        let _ = child.wait();
        let _ = tx.send(Msg::ClaudeExited { key });
    });
}

/// Stop the Claude run of `key`, then read it back → `Msg::Claude`
/// (a failure to stop → `Msg::OpResult { label: "stop Claude" }`).
pub fn stop_claude(repo: &Repo, key: WorktreeKey, epoch: u64) -> Msg {
    let dir = claude::run_dir(&repo.common_dir, &key);
    if let Err(e) = claude::stop(&dir) {
        return Msg::OpResult {
            label: "stop Claude".into(),
            result: Err(err_string(&e)),
            refresh: false,
        };
    }
    load_claude(repo, key, epoch)
}

/// Delete the record of a finished Claude run → `Msg::Claude { Ok(None) }`
/// (failure → `Msg::OpResult { label: "dismiss Claude run" }`).
pub fn dismiss_claude(repo: &Repo, key: WorktreeKey, epoch: u64) -> Msg {
    match claude::discard(&claude::run_dir(&repo.common_dir, &key)) {
        Ok(()) => Msg::Claude {
            key,
            epoch,
            result: Ok(None),
        },
        Err(e) => Msg::OpResult {
            label: "dismiss Claude run".into(),
            result: Err(err_string(&e)),
            refresh: false,
        },
    }
}

/// `gh pr list` for the repository → `Msg::Prs`.
pub fn load_prs(repo: &Repo) -> Msg {
    Msg::Prs(crate::github::load(&repo.root))
}

/// What the worktree changed since `base` → `Msg::Diff` (path echoed).
pub fn load_diff(repo: &Repo, key: WorktreeKey, path: PathBuf, base: Option<&str>) -> Msg {
    let result = review::load(repo, &path, base).map_err(|e| err_string(&e));
    Msg::Diff { key, path, result }
}

/// Merge `key` into `target` → `Msg::Merged`.
pub fn merge_into(
    repo: &Repo,
    key: WorktreeKey,
    target: WorktreeKey,
    req: &MergeRequest,
    writer: &Writer,
) -> Msg {
    Msg::Merged {
        key,
        target,
        target_branch: req.target_branch.clone(),
        result: merge::merge(repo, req, writer).map_err(|e| e.to_string()),
    }
}

/// Commit, push, open a PR → `Msg::Published`.
pub fn publish(repo: &Repo, key: WorktreeKey, req: &PublishRequest, writer: &Writer) -> Msg {
    Msg::Published {
        key,
        result: review::publish(repo, req, writer),
    }
}

/// Push, pull, rebase or switch branches in `path` → `Msg::Synced`.
pub fn sync(repo: &Repo, key: WorktreeKey, path: &Path, op: SyncOp) -> Msg {
    Msg::Synced {
        key,
        result: sync::run(repo, path, &op),
        op,
    }
}

/// Remove merged worktrees one after the other (git serialises worktree
/// administration anyway) → `Msg::Cleaned`.
pub fn clean_merged(repo: &Repo, targets: &[CleanTarget]) -> Msg {
    let mut removed = Vec::new();
    let mut failed = Vec::new();
    for target in targets {
        match merge::clean(repo, target) {
            Ok(()) => removed.push(target.key.clone()),
            Err(e) => failed.push((target.branch.clone(), e)),
        }
    }
    Msg::Cleaned { removed, failed }
}

/// Lock (`Some(reason)`) or unlock (`None`) → `Msg::OpResult { refresh: true }`.
pub fn set_lock(repo: &Repo, path: &Path, lock: Option<&str>) -> Msg {
    let (label, result) = match lock {
        Some(reason) => {
            let reason = Some(reason).filter(|r| !r.trim().is_empty());
            ("lock", repo.lock(path, reason))
        }
        None => ("unlock", repo.unlock(path)),
    };
    Msg::OpResult {
        label: label.into(),
        result: result.map_err(|e| err_string(&e)),
        refresh: true,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;
    use crate::testutil::git;

    /// A repo with one commit; returns (tempdir guard, canonical repo root).
    fn repo() -> (tempfile::TempDir, PathBuf, Repo) {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap().join("repo");
        std::fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q"]);
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "init"]);
        let repo = Repo::discover(&root).unwrap();
        (tmp, root, repo)
    }

    fn new_req(root: &Path, branch: &str) -> NewWorktree {
        NewWorktree {
            path: root
                .parent()
                .unwrap()
                .join("wts")
                .join(branch.replace('/', "-")),
            branch: branch.into(),
            create_branch: true,
            base: None,
        }
    }

    #[test]
    fn handles_partition() {
        assert!(Worker::handles(&Effect::Prune));
        assert!(Worker::handles(&Effect::LoadBranches));
        assert!(!Worker::handles(&Effect::OpenUrl("x".into())));
        assert!(!Worker::handles(&Effect::CopyToClipboard("x".into())));
    }

    #[test]
    fn list_and_snapshot() {
        let (_tmp, root, repo) = repo();
        let Msg::Worktrees(Ok(list)) = list_worktrees(&repo) else {
            panic!("list failed")
        };
        assert_eq!(list.len(), 1);
        std::fs::write(root.join("new.txt"), "x").unwrap();
        let msg = load_snapshot(&repo, WorktreeKey::Main, root.clone(), 5, Some("HEAD"));
        let Msg::Snapshot {
            key,
            path,
            result: Ok(snap),
        } = msg
        else {
            panic!("{msg:?}")
        };
        assert_eq!(key, WorktreeKey::Main);
        assert_eq!(path, root);
        assert_eq!(snap.status.untracked, 1);
        assert_eq!(snap.commits.len(), 1);
        assert_eq!(snap.commits[0].subject, "init");
        assert_eq!(snap.ahead_of_base, Some(0));
        assert!(snap.has_changes(), "untracked file");

        let msg = load_snapshot(&repo, WorktreeKey::Main, root.clone(), 5, Some("nope"));
        let Msg::Snapshot {
            result: Ok(snap), ..
        } = msg
        else {
            panic!("{msg:?}")
        };
        assert_eq!(snap.ahead_of_base, None, "unknown base");
    }

    #[test]
    fn snapshot_error_is_reported() {
        let (tmp, _root, repo) = repo();
        let missing = tmp.path().join("missing");
        let msg = load_snapshot(&repo, WorktreeKey::Linked("x".into()), missing, 5, None);
        assert!(
            matches!(msg, Msg::Snapshot { result: Err(_), .. }),
            "{msg:?}"
        );
    }

    #[test]
    fn branches() {
        let (_tmp, _root, repo) = repo();
        assert_eq!(load_branches(&repo), Msg::Branches(Ok(vec!["main".into()])));
    }

    #[test]
    fn create_then_remove_with_branch() {
        let (_tmp, root, repo) = repo();
        let req = new_req(&root, "feat/x");
        let meta = WorktreeMeta {
            purpose: "p".into(),
            ..WorktreeMeta::default()
        };
        let msg = create(&repo, &req, meta.clone());
        let Msg::Created {
            result: Ok((key, path)),
            meta: m,
            branch,
        } = msg
        else {
            panic!("{msg:?}")
        };
        assert_eq!(m, meta);
        assert_eq!(branch, "feat/x");
        assert!(matches!(key, WorktreeKey::Linked(_)));
        assert!(workspace::same_path(&path, &req.path));

        let msg = remove(
            &repo,
            key.clone(),
            "feat/x".into(),
            &path,
            false,
            Some("feat/x"),
        );
        assert_eq!(
            msg,
            Msg::Removed {
                key,
                name: "feat/x".into(),
                result: Ok(())
            }
        );
        assert!(!path.exists());
        assert!(!repo.branch_exists("feat/x").unwrap());
    }

    #[test]
    fn create_failure_reports_error() {
        let (_tmp, root, repo) = repo();
        let mut req = new_req(&root, "main");
        req.create_branch = true; // branch already exists → git fails
        let msg = create(&repo, &req, WorktreeMeta::default());
        assert!(
            matches!(msg, Msg::Created { result: Err(_), .. }),
            "{msg:?}"
        );
    }

    #[test]
    fn remove_reports_branch_failure() {
        let (_tmp, root, repo) = repo();
        let req = new_req(&root, "feat/y");
        let Msg::Created {
            result: Ok((key, path)),
            ..
        } = create(&repo, &req, WorktreeMeta::default())
        else {
            panic!("create failed")
        };
        let msg = remove(&repo, key, "n".into(), &path, false, Some("does-not-exist"));
        let Msg::Removed { result: Err(e), .. } = msg else {
            panic!("{msg:?}")
        };
        assert!(e.contains("worktree removed"), "{e}");
        assert!(!path.exists());
    }

    #[test]
    fn lock_unlock_and_prune() {
        let (_tmp, root, repo) = repo();
        let req = new_req(&root, "feat/z");
        let Msg::Created {
            result: Ok((_, path)),
            ..
        } = create(&repo, &req, WorktreeMeta::default())
        else {
            panic!("create failed")
        };
        let msg = set_lock(&repo, &path, Some("busy"));
        assert_eq!(
            msg,
            Msg::OpResult {
                label: "lock".into(),
                result: Ok(()),
                refresh: true
            }
        );
        let listed = repo.list_worktrees().unwrap();
        let w = workspace::key_for_path(&listed, &path).unwrap();
        assert_eq!(w.locked.as_deref(), Some("busy"));
        let msg = set_lock(&repo, &path, None);
        assert_eq!(
            msg,
            Msg::OpResult {
                label: "unlock".into(),
                result: Ok(()),
                refresh: true
            }
        );

        std::fs::remove_dir_all(&path).unwrap();
        assert_eq!(
            prune(&repo),
            Msg::OpResult {
                label: "prune".into(),
                result: Ok(()),
                refresh: true
            }
        );
        assert_eq!(repo.list_worktrees().unwrap().len(), 1);
    }

    #[test]
    fn spawn_sends_messages() {
        let (_tmp, root, repo) = repo();
        let (tx, rx) = mpsc::channel();
        let config = Config {
            recent_commits: 3,
            ..Config::default()
        };
        let worker = Worker::new(repo, &config, Some("main"), tx);
        assert_eq!(
            worker.spawn(Effect::OpenUrl("u".into())),
            Some(Effect::OpenUrl("u".into()))
        );
        assert_eq!(
            worker.spawn(Effect::LoadSnapshots(vec![(
                WorktreeKey::Main,
                root.clone()
            )])),
            None
        );
        assert_eq!(worker.spawn(Effect::ListWorktrees), None);
        let mut got = Vec::new();
        for _ in 0..2 {
            got.push(rx.recv_timeout(Duration::from_secs(30)).unwrap());
        }
        assert!(got.iter().any(|m| matches!(m, Msg::Worktrees(Ok(_)))));
        assert!(
            got.iter()
                .any(|m| matches!(m, Msg::Snapshot { result: Ok(_), .. }))
        );
    }
}

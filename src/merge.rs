//! Local merges between worktrees — the "accept" path for repositories
//! without a remote (and an explicit `m` / `wt merge` everywhere).
//!
//! The source worktree's branch is merged into the branch checked out in a
//! target worktree, by running git *in the target worktree*. Nothing is ever
//! left half-done: the target must have no uncommitted changes, and a merge
//! that conflicts is rolled back (`git reset --merge`) with the conflicting
//! files reported, so the target is exactly as it was.

use std::fmt::Write as _;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::compose::Writer;
use crate::git::{Git, Repo, WorktreeInfo};
use crate::meta::{MergeRecord, WorkState, WorktreeMeta};
use crate::model::WorktreeKey;

/// Longest commit subject `wt` writes.
const SUBJECT_MAX_CHARS: usize = 72;

/// How the source branch lands in the target.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MergeStyle {
    /// Always a merge commit (`--no-ff`): the worktree's work stays a unit.
    #[default]
    Merge,
    /// Fast-forward only; refused when the branches have diverged.
    Ff,
    /// One squashed commit on the target.
    Squash,
}

impl MergeStyle {
    pub const ALL: [Self; 3] = [Self::Merge, Self::Ff, Self::Squash];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Ff => "ff",
            Self::Squash => "squash",
        }
    }

    /// What the style does, for the merge dialog.
    pub fn description(self) -> &'static str {
        match self {
            Self::Merge => "merge commit (--no-ff)",
            Self::Ff => "fast-forward only",
            Self::Squash => "one squashed commit",
        }
    }

    /// Next style, wrapping (the TUI dialog cycles with a key).
    #[must_use]
    pub fn next(self) -> Self {
        let i = Self::ALL.iter().position(|s| *s == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }
}

impl std::fmt::Display for MergeStyle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for MergeStyle {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "merge" | "no-ff" => Ok(Self::Merge),
            "ff" | "ff-only" | "fast-forward" => Ok(Self::Ff),
            "squash" => Ok(Self::Squash),
            other => Err(format!(
                "unknown merge style '{other}'; valid styles: merge, ff, squash"
            )),
        }
    }
}

/// What to merge where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeRequest {
    pub source_path: std::path::PathBuf,
    pub source_branch: String,
    pub target_path: std::path::PathBuf,
    pub target_branch: String,
    pub style: MergeStyle,
    /// Commit uncommitted changes in the source first, with this message
    /// (or one the [`Writer`] writes). `None`: a dirty source is refused.
    pub commit_first: Option<String>,
    /// Message of the merge (or squash) commit.
    pub message: String,
}

/// A successful merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeOutcome {
    /// The source branch that was merged.
    pub branch: String,
    /// Uncommitted source changes were committed first.
    pub committed: bool,
    /// Source commit that was merged.
    pub merged_head: String,
    /// Commits of the source that were new to the target.
    pub commits: usize,
    /// Things worth knowing that did not stop the merge (e.g. Claude could
    /// not write the commit message).
    pub notes: Vec<String>,
}

/// Why a merge did not happen. In every case the target is unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeError {
    /// Preconditions not met (dirty target, nothing to merge, …).
    Refused(String),
    /// The source has uncommitted changes and `commit_first` was not given.
    SourceDirty { branch: String },
    /// The merge conflicted and was rolled back.
    Conflict { files: Vec<String> },
    /// git failed for another reason.
    Git(String),
}

impl std::fmt::Display for MergeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(why) | Self::Git(why) => f.write_str(why),
            Self::SourceDirty { branch } => {
                write!(f, "{branch} has uncommitted changes — commit them first")
            }
            Self::Conflict { files } => write!(
                f,
                "merge conflicts in {} — merge aborted, nothing changed",
                file_list(files)
            ),
        }
    }
}

impl From<crate::Error> for MergeError {
    fn from(e: crate::Error) -> Self {
        Self::Git(e.to_string())
    }
}

/// Merge `req.source_branch` into the target worktree. See the module docs.
/// `writer` may write the message for committing uncommitted changes first.
pub fn merge(repo: &Repo, req: &MergeRequest, writer: &Writer) -> Result<MergeOutcome, MergeError> {
    if req.source_branch == req.target_branch {
        return Err(MergeError::Refused(
            "source and target are the same branch".to_owned(),
        ));
    }
    let source = repo.git.at(&req.source_path);
    let target = repo.git.at(&req.target_path);

    let (target_status, source_status) = rayon::join(
        || repo.status(&req.target_path),
        || repo.status(&req.source_path),
    );
    if target_status?.has_tracked_changes() {
        return Err(MergeError::Refused(format!(
            "{} has uncommitted changes — commit or stash them first",
            req.target_branch
        )));
    }

    let source_status = source_status?;
    if source_status.conflicted > 0 {
        return Err(MergeError::Refused(format!(
            "{} has unresolved conflicts",
            req.source_branch
        )));
    }
    let mut notes = Vec::new();
    let committed = if source_status.is_clean() {
        false
    } else {
        let Some(fallback) = &req.commit_first else {
            return Err(MergeError::SourceDirty {
                branch: req.source_branch.clone(),
            });
        };
        source.run(["add", "-A"])?;
        let message = writer.commit_message(&source, fallback, &mut notes);
        source.run(["commit", "--quiet", "-m", &message])?;
        true
    };

    let head = source
        .run(["rev-parse", "--verify", "HEAD"])?
        .trim()
        .to_owned();
    let range = format!("{}..{head}", req.target_branch);
    let commits = target
        .run(["rev-list", "--count", &range])?
        .trim()
        .parse::<usize>()
        .unwrap_or(0);
    if commits == 0 {
        return Err(MergeError::Refused(format!(
            "nothing to merge: {} already contains {}",
            req.target_branch, req.source_branch
        )));
    }

    let attempt = match req.style {
        MergeStyle::Merge => {
            target.run(["merge", "--no-ff", "--no-edit", "-m", &req.message, &head])
        }
        MergeStyle::Ff => target.run(["merge", "--ff-only", &head]).map_err(|_| {
            crate::Error::Invalid(format!(
                "cannot fast-forward {} to {}: the branches have diverged \
                 (use the merge or squash style)",
                req.target_branch, req.source_branch
            ))
        }),
        MergeStyle::Squash => target
            .run(["merge", "--squash", &head])
            .and_then(|_| target.run(["commit", "--quiet", "-m", &req.message])),
    };
    if let Err(e) = attempt {
        return Err(roll_back(repo, &req.target_path, e));
    }
    Ok(MergeOutcome {
        branch: req.source_branch.clone(),
        committed,
        merged_head: head,
        commits,
        notes,
    })
}

/// Undo a failed merge in `target` and classify the failure.
fn roll_back(repo: &Repo, target: &Path, error: crate::Error) -> MergeError {
    let git = repo.git.at(target);
    let files = conflicted_files(&git);
    // Restores the index and work tree as they were before the merge (the
    // target was clean, so nothing of the user's is lost). Harmless when
    // git already refused before touching anything.
    let _ = git.run(["reset", "--quiet", "--merge"]);
    if files.is_empty() {
        match error {
            crate::Error::Invalid(why) => MergeError::Refused(why),
            other => MergeError::Git(other.to_string()),
        }
    } else {
        MergeError::Conflict { files }
    }
}

/// Files with unresolved conflicts in the worktree of `git`.
pub(crate) fn conflicted_files(git: &Git) -> Vec<String> {
    git.run(["diff", "--name-only", "--diff-filter=U", "-z"])
        .unwrap_or_default()
        .split('\0')
        .filter(|f| !f.is_empty())
        .map(str::to_owned)
        .collect()
}

/// `a, b, c, d, e and 2 more`: the first five of `files`.
pub(crate) fn file_list(files: &[String]) -> String {
    let shown: Vec<&str> = files.iter().take(5).map(String::as_str).collect();
    let more = files.len().saturating_sub(shown.len());
    let mut out = shown.join(", ");
    if more > 0 {
        let _ = write!(out, " and {more} more");
    }
    out
}

// ----------------------------------------------------------- decisions

/// Strip a remote prefix (`origin/main` → `main`) from a base ref.
pub fn local_branch_of(base: &str) -> &str {
    base.split_once('/')
        .filter(|(remote, _)| *remote == "origin" || *remote == "upstream")
        .map_or(base, |(_, branch)| branch)
}

/// Worktrees that `source` can be merged into: another live checkout on a
/// branch.
pub fn targets<'a>(
    worktrees: impl IntoIterator<Item = &'a WorktreeInfo>,
    source: &WorktreeKey,
) -> Vec<&'a WorktreeInfo> {
    worktrees
        .into_iter()
        .filter(|w| &w.key != source && w.has_checkout() && w.branch.is_some())
        .collect()
}

/// The natural target among `candidates`: the worktree that has the base
/// branch checked out, else the main worktree, else the first.
pub fn default_target<'a>(
    candidates: &[&'a WorktreeInfo],
    base: Option<&str>,
) -> Option<&'a WorktreeInfo> {
    let base = base.map(local_branch_of);
    candidates
        .iter()
        .find(|w| base.is_some() && w.branch.as_deref() == base)
        .or_else(|| candidates.iter().find(|w| w.is_main))
        .or_else(|| candidates.first())
        .copied()
}

/// Commit subject for work in a worktree: its purpose, else the first line
/// of `fallback` (e.g. the Claude prompt), else `Work on <branch>`; at most
/// [`SUBJECT_MAX_CHARS`] characters.
pub fn subject(meta: &WorktreeMeta, fallback: Option<&str>, branch: &str) -> String {
    let first = |s: &str| {
        s.lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(str::to_owned)
    };
    let text = first(&meta.purpose)
        .or_else(|| fallback.and_then(first))
        .unwrap_or_else(|| format!("Work on {branch}"));
    if text.chars().count() <= SUBJECT_MAX_CHARS {
        return text;
    }
    let cut: String = text.chars().take(SUBJECT_MAX_CHARS - 1).collect();
    format!("{}…", cut.trim_end())
}

/// Message of the commit `style` creates on the target: a merge commit
/// names the branch, a squashed commit is the work itself. (Fast-forwards
/// create no commit; the merge message is kept for the record.)
pub fn commit_message(style: MergeStyle, branch: &str, subject: &str) -> String {
    match style {
        MergeStyle::Squash => subject.to_owned(),
        MergeStyle::Merge | MergeStyle::Ff => format!("Merge {branch}: {subject}"),
    }
}

/// Record a successful merge in the source worktree's metadata and mark it
/// done — unless it is the main worktree (merging it somewhere, e.g. to
/// bring a feature branch up to date, does not finish it). Returns whether
/// it was marked done.
pub fn mark_merged(
    meta: &mut WorktreeMeta,
    is_main: bool,
    target_branch: &str,
    outcome: &MergeOutcome,
    now: i64,
) -> bool {
    meta.merged = Some(MergeRecord {
        into: target_branch.to_owned(),
        branch: outcome.branch.clone(),
        head: outcome.merged_head.clone(),
        at: now,
    });
    if !is_main {
        meta.state = WorkState::Done;
    }
    !is_main
}

// -------------------------------------------------------------- cleanup

/// A merged worktree to remove together with its branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanTarget {
    pub key: WorktreeKey,
    pub path: std::path::PathBuf,
    pub branch: String,
    /// Commit the branch must still point at (what was merged).
    pub head: String,
    /// Why it counts as merged, e.g. `PR #12 merged` / `merged into main`.
    pub reason: String,
}

/// Whether a worktree's work has landed and it can go.
///
/// - `None`: not merged (as far as `wt` knows).
/// - `Some(Err(why))`: merged, but removing it could lose something.
/// - `Some(Ok(target))`: safe to remove, branch included.
///
/// Merged means: `wt` merged it locally or its PR was merged — and in both
/// cases the branch still points at the merged commit, so force-deleting it
/// (needed after squash merges) loses nothing. `dirty` is the worktree's
/// status (`None` = unknown, which is never safe); `claude_busy`: Claude is
/// working there.
pub fn cleanable(
    info: &WorktreeInfo,
    meta: &WorktreeMeta,
    pr: Option<&crate::github::PullRequest>,
    dirty: Option<bool>,
    claude_busy: bool,
) -> Option<Result<CleanTarget, String>> {
    if info.is_main || !info.has_checkout() {
        return None;
    }
    let branch = info.branch.as_ref()?;
    let head = info.head.as_deref()?;
    // A record of another branch says nothing about the one checked out now.
    let merged = meta
        .merged
        .as_ref()
        .filter(|m| m.branch.is_empty() || m.branch == *branch);
    let reason = if let Some(m) = merged.filter(|m| m.head == head) {
        format!("merged into {}", m.into)
    } else if let Some(pr) = pr.filter(|p| p.state == crate::github::PrState::Merged) {
        if pr.head_oid != head {
            return Some(Err(format!(
                "PR #{} was merged, but the branch has changed since",
                pr.number
            )));
        }
        format!("PR #{} merged", pr.number)
    } else if merged.is_some() {
        return Some(Err(
            "merged, but the branch has new commits since".to_owned()
        ));
    } else {
        return None;
    };
    if info.locked.is_some() {
        return Some(Err("locked".to_owned()));
    }
    match dirty {
        Some(false) => {}
        Some(true) => return Some(Err("has uncommitted or untracked files".to_owned())),
        None => return Some(Err("git status unknown".to_owned())),
    }
    if claude_busy {
        return Some(Err("Claude is working there".to_owned()));
    }
    Some(Ok(CleanTarget {
        key: info.key.clone(),
        path: info.path.clone(),
        branch: branch.clone(),
        head: head.to_owned(),
        reason,
    }))
}

/// Remove a merged worktree and force-delete its branch, re-checking first
/// that nothing changed since [`cleanable`] approved it. A Claude run there
/// is stopped and its record dropped.
pub fn clean(repo: &Repo, target: &CleanTarget) -> Result<(), String> {
    let git = repo.git.at(&target.path);
    let head = git
        .run(["rev-parse", "--verify", "HEAD"])
        .map_err(|e| e.to_string())?;
    if head.trim() != target.head {
        return Err("the branch has new commits".to_owned());
    }
    if !repo
        .status(&target.path)
        .map_err(|e| e.to_string())?
        .is_clean()
    {
        return Err("it has uncommitted or untracked files".to_owned());
    }
    // Not forced: only the branch delete is (squash merges leave it
    // "unmerged" as far as git knows).
    crate::worker::remove_worktree_and_branch(repo, &target.key, &target.path, false, None)?;
    repo.delete_branch(&target.branch, true)
        .map_err(|e| format!("worktree removed, but deleting the branch failed: {e}"))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::git::NewWorktree;
    use crate::testutil::git;

    /// Repo on `main` with `a.txt`, plus a linked worktree on `feat`.
    fn setup() -> (tempfile::TempDir, Repo, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap().join("repo");
        std::fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q"]);
        // Identity for commits wt makes (the runner inherits the env).
        git(&root, &["config", "user.name", "t"]);
        git(&root, &["config", "user.email", "t@t"]);
        git(&root, &["config", "commit.gpgsign", "false"]);
        std::fs::write(root.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "init"]);
        let repo = Repo::discover(&root).unwrap();
        let feat = root.parent().unwrap().join("feat");
        repo.add_worktree(&NewWorktree {
            path: feat.clone(),
            branch: "feat".into(),
            create_branch: true,
            base: None,
        })
        .unwrap();
        (tmp, repo, root, feat)
    }

    fn req(root: &Path, feat: &Path, style: MergeStyle) -> MergeRequest {
        MergeRequest {
            source_path: feat.to_path_buf(),
            source_branch: "feat".into(),
            target_path: root.to_path_buf(),
            target_branch: "main".into(),
            style,
            commit_first: Some("Add b".into()),
            message: "Merge feat: Add b".into(),
        }
    }

    fn subjects(dir: &Path) -> Vec<String> {
        git(dir, &["log", "--format=%s"])
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn commits_dirty_source_then_merges_with_a_merge_commit() {
        let (_tmp, repo, root, feat) = setup();
        std::fs::write(feat.join("b.txt"), "b\n").unwrap();
        let out = merge(
            &repo,
            &req(&root, &feat, MergeStyle::Merge),
            &Writer::default(),
        )
        .unwrap();
        assert!(out.committed);
        assert_eq!(out.commits, 1);
        assert_eq!(out.merged_head, git(&feat, &["rev-parse", "HEAD"]).trim());
        assert!(root.join("b.txt").exists());
        let log = subjects(&root);
        assert_eq!(log[0], "Merge feat: Add b");
        assert!(log.contains(&"Add b".to_owned()), "{log:?}");
    }

    #[test]
    fn fast_forward_and_squash() {
        let (_tmp, repo, root, feat) = setup();
        std::fs::write(feat.join("b.txt"), "b\n").unwrap();
        merge(
            &repo,
            &req(&root, &feat, MergeStyle::Ff),
            &Writer::default(),
        )
        .unwrap();
        assert_eq!(
            subjects(&root)[0],
            "Add b",
            "fast-forwarded, no merge commit"
        );

        std::fs::write(feat.join("c.txt"), "c\n").unwrap();
        git(&feat, &["add", "."]);
        git(&feat, &["commit", "-q", "-m", "wip 1"]);
        std::fs::write(feat.join("d.txt"), "d\n").unwrap();
        git(&feat, &["add", "."]);
        git(&feat, &["commit", "-q", "-m", "wip 2"]);
        let mut squash = req(&root, &feat, MergeStyle::Squash);
        squash.message = "Squashed work".into();
        let out = merge(&repo, &squash, &Writer::default()).unwrap();
        assert_eq!(out.commits, 2);
        assert!(!out.committed);
        assert_eq!(subjects(&root)[..2], ["Squashed work", "Add b"]);
        assert!(root.join("d.txt").exists());
    }

    #[test]
    fn diverged_fast_forward_is_refused_and_target_untouched() {
        let (_tmp, repo, root, feat) = setup();
        std::fs::write(feat.join("b.txt"), "b\n").unwrap();
        std::fs::write(root.join("m.txt"), "m\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "main moves"]);
        let err = merge(
            &repo,
            &req(&root, &feat, MergeStyle::Ff),
            &Writer::default(),
        )
        .unwrap_err();
        assert!(
            matches!(&err, MergeError::Refused(m) if m.contains("diverged")),
            "{err:?}"
        );
        assert_eq!(subjects(&root)[0], "main moves");
    }

    #[test]
    fn conflicts_are_rolled_back() {
        let (_tmp, repo, root, feat) = setup();
        std::fs::write(feat.join("a.txt"), "one\nFEAT\nthree\n").unwrap();
        std::fs::write(root.join("a.txt"), "one\nMAIN\nthree\n").unwrap();
        git(&root, &["commit", "-q", "-am", "main edit"]);
        for style in [MergeStyle::Merge, MergeStyle::Squash] {
            let err = merge(&repo, &req(&root, &feat, style), &Writer::default()).unwrap_err();
            assert_eq!(
                err,
                MergeError::Conflict {
                    files: vec!["a.txt".into()]
                },
                "{style}"
            );
            assert!(err.to_string().contains("nothing changed"));
            assert!(
                repo.status(&root).unwrap().is_clean(),
                "{style}: target restored"
            );
            assert_eq!(
                std::fs::read_to_string(root.join("a.txt")).unwrap(),
                "one\nMAIN\nthree\n"
            );
        }
    }

    #[test]
    fn refusals() {
        let (_tmp, repo, root, feat) = setup();
        let err = merge(
            &repo,
            &req(&root, &feat, MergeStyle::Merge),
            &Writer::default(),
        )
        .unwrap_err();
        assert!(
            matches!(&err, MergeError::Refused(m) if m.contains("nothing to merge")),
            "{err:?}"
        );

        std::fs::write(feat.join("b.txt"), "b\n").unwrap();
        let mut no_commit = req(&root, &feat, MergeStyle::Merge);
        no_commit.commit_first = None;
        let err = merge(&repo, &no_commit, &Writer::default()).unwrap_err();
        assert!(
            matches!(&err, MergeError::SourceDirty { branch } if branch == "feat"),
            "{err:?}"
        );

        std::fs::write(root.join("a.txt"), "dirty\n").unwrap();
        let err = merge(
            &repo,
            &req(&root, &feat, MergeStyle::Merge),
            &Writer::default(),
        )
        .unwrap_err();
        assert!(
            matches!(&err, MergeError::Refused(m) if m.contains("main has uncommitted")),
            "{err:?}"
        );
        assert!(
            feat.join("b.txt").exists() && !repo.status(&feat).unwrap().is_clean(),
            "source not committed when the target is refused"
        );
    }

    fn info(key: WorktreeKey, branch: &str, is_main: bool) -> WorktreeInfo {
        WorktreeInfo {
            path: PathBuf::from(format!("/w/{branch}")),
            head: Some("h".into()),
            branch: Some(branch.into()),
            is_main,
            is_bare: false,
            is_detached: false,
            locked: None,
            prunable: None,
            key,
        }
    }

    #[test]
    fn target_selection() {
        let main = info(WorktreeKey::Main, "dev", true);
        let trunk = info(WorktreeKey::Linked("trunk".into()), "main", false);
        let feat = info(WorktreeKey::Linked("feat".into()), "feat", false);
        let mut detached = info(WorktreeKey::Linked("d".into()), "x", false);
        detached.branch = None;
        let all = [main.clone(), trunk.clone(), feat.clone(), detached];
        let cands = targets(&all, &feat.key);
        assert_eq!(cands.len(), 2, "not itself, not detached");
        assert_eq!(
            default_target(&cands, Some("origin/main")).unwrap().key,
            trunk.key
        );
        assert_eq!(default_target(&cands, Some("trunk")).unwrap().key, main.key);
        assert_eq!(default_target(&cands, None).unwrap().key, main.key);
        assert!(default_target(&[], Some("main")).is_none());
    }

    #[test]
    fn subjects_and_messages() {
        let mut meta = WorktreeMeta::default();
        assert_eq!(subject(&meta, None, "feat/x"), "Work on feat/x");
        assert_eq!(
            subject(&meta, Some("\n  Fix the bug\nmore"), "b"),
            "Fix the bug"
        );
        meta.purpose = "Login flow".into();
        assert_eq!(subject(&meta, Some("ignored"), "b"), "Login flow");
        meta.purpose = "x".repeat(100);
        let s = subject(&meta, None, "b");
        assert_eq!(s.chars().count(), SUBJECT_MAX_CHARS);
        assert!(s.ends_with('…'));
        assert_eq!(commit_message(MergeStyle::Squash, "feat", "Login"), "Login");
        assert_eq!(
            commit_message(MergeStyle::Merge, "feat", "Login"),
            "Merge feat: Login"
        );
        assert_eq!(local_branch_of("origin/main"), "main");
        assert_eq!(local_branch_of("feat/x"), "feat/x");
    }

    #[test]
    fn mark_merged_finishes_all_but_main() {
        let outcome = MergeOutcome {
            branch: "feat".into(),
            committed: false,
            merged_head: "abc".into(),
            commits: 1,
            notes: Vec::new(),
        };
        let mut meta = WorktreeMeta::default();
        assert!(mark_merged(&mut meta, false, "main", &outcome, 7));
        assert_eq!(meta.state, WorkState::Done);
        assert_eq!(
            meta.merged,
            Some(MergeRecord {
                into: "main".into(),
                branch: "feat".into(),
                head: "abc".into(),
                at: 7,
            })
        );
        let mut main = WorktreeMeta::default();
        assert!(!mark_merged(&mut main, true, "feat", &outcome, 7));
        assert_ne!(main.state, WorkState::Done);
        assert!(main.merged.is_some());
    }

    fn merged_pr(head: &str) -> crate::github::PullRequest {
        crate::github::PullRequest {
            number: 12,
            title: "t".into(),
            url: "u".into(),
            state: crate::github::PrState::Merged,
            review: None,
            checks: crate::github::Checks::None,
            branch: "feat".into(),
            head_oid: head.into(),
        }
    }

    #[test]
    fn cleanable_rules() {
        let wt = info(WorktreeKey::Linked("feat".into()), "feat", false);
        let mut meta = WorktreeMeta::default();
        assert_eq!(cleanable(&wt, &meta, None, Some(false), false), None);

        let target = cleanable(&wt, &meta, Some(&merged_pr("h")), Some(false), false)
            .unwrap()
            .unwrap();
        assert_eq!(target.reason, "PR #12 merged");
        assert_eq!(target.head, "h");
        let moved = cleanable(&wt, &meta, Some(&merged_pr("other")), Some(false), false).unwrap();
        assert!(moved.unwrap_err().contains("changed since"));
        let dirty = cleanable(&wt, &meta, Some(&merged_pr("h")), Some(true), false).unwrap();
        assert!(dirty.unwrap_err().contains("uncommitted"));
        let unknown = cleanable(&wt, &meta, Some(&merged_pr("h")), None, false).unwrap();
        assert!(unknown.is_err());
        let busy = cleanable(&wt, &meta, Some(&merged_pr("h")), Some(false), true).unwrap();
        assert!(busy.unwrap_err().contains("Claude"));

        meta.merged = Some(MergeRecord {
            into: "main".into(),
            head: "h".into(),
            at: 1,
            ..MergeRecord::default()
        });
        let local = cleanable(&wt, &meta, None, Some(false), false)
            .unwrap()
            .unwrap();
        assert_eq!(
            local.reason, "merged into main",
            "old records have no branch"
        );
        meta.merged.as_mut().unwrap().branch = "feat".into();
        assert!(cleanable(&wt, &meta, None, Some(false), false).is_some());
        // The worktree switched to a new branch at the merged commit.
        meta.merged.as_mut().unwrap().branch = "other".into();
        assert_eq!(cleanable(&wt, &meta, None, Some(false), false), None);
        meta.merged.as_mut().unwrap().branch = "feat".into();
        meta.merged.as_mut().unwrap().head = "older".into();
        assert!(
            cleanable(&wt, &meta, None, Some(false), false)
                .unwrap()
                .is_err()
        );

        let mut locked = wt.clone();
        locked.locked = Some(String::new());
        assert!(
            cleanable(&locked, &meta, Some(&merged_pr("h")), Some(false), false)
                .unwrap()
                .is_err()
        );
        let main = info(WorktreeKey::Main, "main", true);
        assert_eq!(
            cleanable(&main, &meta, Some(&merged_pr("h")), Some(false), false),
            None
        );
    }

    #[test]
    fn clean_removes_worktree_and_squash_merged_branch() {
        let (_tmp, repo, root, feat) = setup();
        std::fs::write(feat.join("b.txt"), "b\n").unwrap();
        let out = merge(
            &repo,
            &req(&root, &feat, MergeStyle::Squash),
            &Writer::default(),
        )
        .unwrap();
        let listed = repo.list_worktrees().unwrap();
        let wt = listed
            .iter()
            .find(|w| w.branch.as_deref() == Some("feat"))
            .unwrap();
        let mut meta = WorktreeMeta::default();
        mark_merged(&mut meta, false, "main", &out, 1);
        let target = cleanable(wt, &meta, None, Some(false), false)
            .unwrap()
            .unwrap();

        std::fs::write(feat.join("late.txt"), "x").unwrap();
        assert!(clean(&repo, &target).unwrap_err().contains("untracked"));
        std::fs::remove_file(feat.join("late.txt")).unwrap();

        clean(&repo, &target).unwrap();
        assert!(!feat.exists());
        assert!(
            !repo.branch_exists("feat").unwrap(),
            "squash-merged branch force-deleted"
        );
    }

    #[test]
    fn styles_parse_and_cycle() {
        assert_eq!("ff-only".parse::<MergeStyle>(), Ok(MergeStyle::Ff));
        assert_eq!("Squash".parse::<MergeStyle>(), Ok(MergeStyle::Squash));
        assert!("rebase".parse::<MergeStyle>().is_err());
        assert_eq!(MergeStyle::Squash.next(), MergeStyle::Merge);
    }
}

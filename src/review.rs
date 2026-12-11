//! The review queue's git side: what a worktree changed relative to its
//! base, and publishing accepted work (commit → push → pull request).
//!
//! Local-only repositories accept by merging instead; see [`crate::merge`].

use std::path::Path;

use crate::compose::Writer;
use crate::git::{CommitInfo, Repo};
use crate::semantic::{ChangeKind, EntityDiff, SemanticSummary};
use crate::{github, semantic, sync};

/// Longest patch kept for display, in lines.
pub const MAX_DIFF_LINES: usize = 20_000;
/// At most this many commits since the base are listed.
const MAX_COMMITS: usize = 50;

/// Everything a worktree changed since it left its base.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewDiff {
    /// The ref the diff is against (`main`, or `HEAD` without a base).
    pub base: String,
    /// Commits on the branch since the merge base, newest first.
    pub commits: Vec<CommitInfo>,
    /// Untracked files (not part of `patch`).
    pub untracked: Vec<String>,
    /// Unified diff of tracked files: merge base → working tree.
    pub patch: Vec<String>,
    /// `patch` was cut at [`MAX_DIFF_LINES`].
    pub truncated: bool,
    pub files: usize,
    pub added: usize,
    pub removed: usize,
    /// The same changes (untracked files included), entity by entity.
    pub semantic: SemanticSummary,
    /// `patch` indices of the hunks where changed entities start, sorted.
    pub anchors: Vec<usize>,
}

impl ReviewDiff {
    /// No commits, no tracked changes and no untracked files.
    pub fn is_empty(&self) -> bool {
        self.commits.is_empty() && self.patch.is_empty() && self.untracked.is_empty()
    }
}

/// Diff of the worktree at `path` against the merge base of `base` and
/// HEAD: committed *and* uncommitted work, which is what a Claude run leaves
/// behind. Without a usable base the diff is against HEAD.
pub fn load(repo: &Repo, path: &Path, base: Option<&str>) -> crate::Result<ReviewDiff> {
    let git = repo.git.at(path);
    let has_head = git
        .try_run(["rev-parse", "--verify", "-q", "HEAD"])?
        .is_some();
    let merge_base = match base.filter(|_| has_head) {
        Some(base) => git
            .try_run(["merge-base", base, "HEAD"])?
            .map(|out| out.trim().to_owned())
            .filter(|s| !s.is_empty()),
        None => None,
    };
    let (label, from) = match (&merge_base, base) {
        (Some(mb), Some(base)) => (base.to_owned(), Some(mb.clone())),
        _ if has_head => ("HEAD".to_owned(), Some("HEAD".to_owned())),
        _ => ("(no commits)".to_owned(), None),
    };

    let mut args = vec![
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--find-renames",
        // Whatever `diff.noprefix` / `diff.mnemonicPrefix` say: `anchors`
        // reads file names from `--- a/` and `+++ b/`.
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ];
    if let Some(from) = &from {
        args.push(from);
    }
    args.push("--");

    // Independent of each other: run them side by side.
    let (commits, (patch_text, untracked)) = rayon::join(
        || match &merge_base {
            Some(mb) => repo.log(path, &format!("{mb}..HEAD"), MAX_COMMITS),
            None => Ok(Vec::new()),
        },
        || {
            rayon::join(
                || git.run(&args),
                || git.run(["ls-files", "--others", "--exclude-standard", "-z"]),
            )
        },
    );
    let mut diff = parse_patch(&patch_text?);
    diff.base = label;
    diff.commits = commits?;
    diff.untracked = untracked?
        .split('\0')
        .filter(|f| !f.is_empty())
        .map(str::to_owned)
        .collect();
    // A summary that cannot be made never costs the review its line diff.
    diff.semantic = semantic::load(&git, from.as_deref(), &diff.untracked).unwrap_or_else(|e| {
        SemanticSummary {
            unavailable: Some(format!("semantic diff unavailable: {e}")),
            ..SemanticSummary::default()
        }
    });
    diff.anchors = anchors(&diff.patch, &diff.semantic.entities);
    Ok(diff)
}

/// For each entity whose logic changed (cosmetic edits are skipped),
/// the index in `patch` of the first hunk header (`@@`) of its file that
/// overlaps it — its new lines, or its old lines once deleted. Sorted,
/// without duplicates.
pub fn anchors(patch: &[String], entities: &[EntityDiff]) -> Vec<usize> {
    struct Hunk<'a> {
        file: &'a str,
        index: usize,
        old: (usize, usize),
        new: (usize, usize),
    }
    let overlaps = |(start, count): (usize, usize), (a, b): (usize, usize)| {
        start <= b && a < start + count.max(1)
    };
    let mut hunks = Vec::new();
    let mut file = "";
    // File names only come from the header lines before a file's first hunk:
    // a removed line can look like `--- a/…` too.
    let mut in_header = false;
    for (index, line) in patch.iter().enumerate() {
        if line.starts_with("diff --git ") {
            in_header = true;
        } else if let Some(path) = line.strip_prefix("--- a/").filter(|_| in_header) {
            file = path;
        } else if let Some(path) = line.strip_prefix("+++ b/").filter(|_| in_header) {
            file = path;
        } else if let Some((old, new)) = hunk_ranges(line) {
            in_header = false;
            hunks.push(Hunk {
                file,
                index,
                old,
                new,
            });
        }
    }
    let mut out: Vec<usize> = entities
        .iter()
        .filter(|e| !e.cosmetic)
        .filter_map(|e| {
            let deleted = e.change == ChangeKind::Deleted;
            let range = if deleted { e.old_lines? } else { e.lines? };
            hunks
                .iter()
                .find(|h| h.file == e.file && overlaps(if deleted { h.old } else { h.new }, range))
                .map(|h| h.index)
        })
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// `(start, count)` of the old and new side of a `@@ -a,b +c,d @@` line.
fn hunk_ranges(line: &str) -> Option<((usize, usize), (usize, usize))> {
    let ranges = line.strip_prefix("@@ -")?.split(" @@").next()?;
    let (old, new) = ranges.split_once(" +")?;
    let range = |r: &str| -> Option<(usize, usize)> {
        match r.split_once(',') {
            Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
            None => Some((r.parse().ok()?, 1)),
        }
    };
    Some((range(old)?, range(new)?))
}

/// Split a unified diff into lines and count files and +/- lines.
pub fn parse_patch(text: &str) -> ReviewDiff {
    let mut diff = ReviewDiff::default();
    for line in text.lines() {
        if line.starts_with("diff --git ") {
            diff.files += 1;
        } else if line.starts_with('+') && !line.starts_with("+++ ") {
            diff.added += 1;
        } else if line.starts_with('-') && !line.starts_with("--- ") {
            diff.removed += 1;
        }
        if diff.patch.len() < MAX_DIFF_LINES {
            diff.patch.push(line.to_owned());
        } else {
            diff.truncated = true;
        }
    }
    diff
}

// ----------------------------------------------------------- publishing

/// Accepted work to publish as a pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishRequest {
    pub path: std::path::PathBuf,
    pub branch: String,
    /// PR base branch (without remote prefix), if known.
    pub base: Option<String>,
    /// PR title, and the commit message for uncommitted changes.
    pub title: String,
    pub body: String,
}

/// What publishing did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishOutcome {
    pub committed: bool,
    /// Remote pushed to.
    pub remote: String,
    pub pr_url: String,
    /// A new PR was opened (else an open one was reused).
    pub created: bool,
    /// Things worth knowing that did not stop publishing (e.g. Claude
    /// could not write the commit message).
    pub notes: Vec<String>,
}

/// Commit any uncommitted changes, push the branch (publishing it when the
/// remote does not have it yet, force-pushing with a lease after a rebase;
/// see [`sync::push`]) and open a pull
/// request — or reuse the open one. `writer` may write the commit message
/// and the PR.
pub fn publish(
    repo: &Repo,
    req: &PublishRequest,
    writer: &Writer,
) -> Result<PublishOutcome, String> {
    publish_with(github::GH, repo, req, writer)
}

/// [`publish`] with an explicit `gh` program.
pub fn publish_with(
    gh: &str,
    repo: &Repo,
    req: &PublishRequest,
    writer: &Writer,
) -> Result<PublishOutcome, String> {
    let git = repo.git.at(&req.path);
    let err = |e: crate::Error| e.to_string();
    let status = repo.status(&req.path).map_err(err)?;
    if status.conflicted > 0 {
        return Err(format!("{} has unresolved conflicts", req.branch));
    }
    // Before committing anything: without a remote there is nothing to do.
    let remote = sync::default_remote(&git.run(["remote"]).map_err(err)?)
        .ok_or("this repository has no remote to push to — merge locally with m instead")?;
    let mut notes = Vec::new();
    let committed = !status.is_clean();
    if committed {
        git.run(["add", "-A"]).map_err(err)?;
        let message = writer.commit_message(&git, &req.title, &mut notes);
        git.run(["commit", "--quiet", "-m", &message])
            .map_err(err)?;
    }
    if sync::push(&git, &remote, &req.branch).map_err(err)? {
        notes.push(format!(
            "force-pushed {} with --force-with-lease: its history was rewritten (rebased)",
            req.branch
        ));
    }
    let open = github::for_branch_with(gh, &req.path, &req.branch)
        .map_err(|e| format!("pushed, but looking up the PR failed: {e}"))?
        .filter(|pr| pr.state.is_open());
    let (pr_url, created) = if let Some(pr) = open {
        (pr.url, false)
    } else {
        let base = req.base.as_deref();
        let diff_base = base.map(|b| remote_ref(&git, &remote, b));
        let (title, body) = writer.pull_request(
            &git,
            diff_base.as_deref(),
            &req.title,
            &req.body,
            &mut notes,
        );
        let url = github::create_pr(gh, &req.path, &req.branch, base, &title, &body)
            .map_err(|e| format!("pushed, but opening the PR failed: {e}"))?;
        (url, true)
    };
    Ok(PublishOutcome {
        committed,
        remote,
        pr_url,
        created,
        notes,
    })
}

/// `<remote>/<branch>` if that remote-tracking branch exists — what the PR
/// is compared against, unlike a possibly stale local `branch` — else
/// `branch`.
fn remote_ref(git: &crate::git::Git, remote: &str, branch: &str) -> String {
    let tracking = format!("{remote}/{branch}");
    let refname = format!("refs/remotes/{tracking}");
    let exists = git
        .try_run(["show-ref", "--verify", "--quiet", &refname])
        .is_ok_and(|found| found.is_some());
    if exists { tracking } else { branch.to_owned() }
}

/// Whether the repository has any remote (decides between publishing a PR
/// and merging locally).
pub fn has_remote(repo: &Repo) -> bool {
    repo.git
        .run(["remote"])
        .is_ok_and(|out| sync::default_remote(&out).is_some())
}

/// PR body for work done by Claude: the purpose, the prompt (quoted) and
/// Claude's own summary.
pub fn pr_body(purpose: &str, prompt: Option<&str>, result: Option<&str>) -> String {
    let mut body = String::new();
    if !purpose.trim().is_empty() {
        body.push_str(purpose.trim());
        body.push_str("\n\n");
    }
    if let Some(prompt) = prompt.map(str::trim).filter(|p| !p.is_empty()) {
        body.push_str("Prompt given to Claude Code:\n\n");
        for line in prompt.lines() {
            body.push_str("> ");
            body.push_str(line);
            body.push('\n');
        }
        body.push('\n');
    }
    if let Some(result) = result.map(str::trim).filter(|r| !r.is_empty()) {
        body.push_str("Claude's summary:\n\n");
        body.push_str(result);
        body.push('\n');
    }
    body.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;
    use crate::testutil::git;

    const PATCH: &str = "diff --git a/a.rs b/a.rs
index 1..2 100644
--- a/a.rs
+++ b/a.rs
@@ -1,2 +1,2 @@
-old
+new
+more
 same
diff --git a/b.rs b/b.rs
--- a/b.rs
+++ b/b.rs
@@ -1 +0,0 @@
-gone
";

    #[test]
    fn patch_counts() {
        let d = parse_patch(PATCH);
        assert_eq!((d.files, d.added, d.removed), (2, 2, 2));
        assert_eq!(d.patch.len(), PATCH.lines().count());
        assert!(!d.truncated);
        assert_eq!(parse_patch("").patch, Vec::<String>::new());
    }

    #[test]
    fn patch_is_capped() {
        let big = "+x\n".repeat(MAX_DIFF_LINES + 5);
        let d = parse_patch(&big);
        assert_eq!(d.patch.len(), MAX_DIFF_LINES);
        assert!(d.truncated);
        assert_eq!(d.added, MAX_DIFF_LINES + 5, "counts cover everything");
    }

    #[test]
    fn body_layout() {
        assert_eq!(pr_body("", None, None), "");
        let body = pr_body("Login", Some("fix it\nplease"), Some("Done."));
        assert_eq!(
            body,
            "Login\n\nPrompt given to Claude Code:\n\n> fix it\n> please\n\nClaude's summary:\n\nDone."
        );
    }

    /// Fake `gh`: `pr list` answers from `$dir/prs.json`, `pr create`
    /// records its arguments and prints a URL.
    fn fake_gh(dir: &Path) -> String {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("gh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 d='{}'\n\
                 case \"$1 $2\" in\n\
                 'pr list') cat \"$d/prs.json\" ;;\n\
                 'pr create') printf '%s\\n' \"$@\" > \"$d/create-args\"; echo 'https://github.com/o/r/pull/77' ;;\n\
                 *) exit 1 ;;\n\
                 esac\n",
                dir.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script.display().to_string()
    }

    #[test]
    fn publish_commits_pushes_and_opens_or_reuses_a_pr() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let root = base.join("repo");
        std::fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q"]);
        for (k, v) in [
            ("user.name", "t"),
            ("user.email", "t@t"),
            ("commit.gpgsign", "false"),
        ] {
            git(&root, &["config", k, v]);
        }
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "init"]);
        let remote = base.join("remote.git");
        git(&base, &["init", "-q", "--bare", remote.to_str().unwrap()]);
        git(
            &root,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git(&root, &["checkout", "-q", "-b", "feat"]);
        std::fs::write(root.join("b.txt"), "b\n").unwrap();
        std::fs::write(base.join("prs.json"), "[]").unwrap();
        let gh = fake_gh(&base);
        let repo = Repo::discover(&root).unwrap();
        assert!(has_remote(&repo));
        let req = PublishRequest {
            path: root.clone(),
            branch: "feat".into(),
            base: Some("main".into()),
            title: "Add b".into(),
            body: "Body".into(),
        };

        let out = publish_with(&gh, &repo, &req, &Writer::default()).unwrap();
        assert!(out.committed && out.created);
        assert_eq!(out.remote, "origin");
        assert_eq!(out.pr_url, "https://github.com/o/r/pull/77");
        let args = std::fs::read_to_string(base.join("create-args")).unwrap();
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            [
                "pr", "create", "--head", "feat", "--title", "Add b", "--body", "Body", "--base",
                "main"
            ]
        );
        assert!(repo.status(&root).unwrap().is_clean());
        let pushed = Command::new("git")
            .args([
                "--git-dir",
                remote.to_str().unwrap(),
                "log",
                "--format=%s",
                "-1",
                "feat",
            ])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&pushed.stdout), "Add b\n");

        // Second time: upstream set, an open PR exists → reused, nothing to commit.
        let head = String::from_utf8(
            Command::new("git")
                .args(["-C", root.to_str().unwrap(), "rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        std::fs::write(
            base.join("prs.json"),
            format!(
                r#"[{{"number": 77, "url": "https://github.com/o/r/pull/77", "state": "OPEN",
                      "headRefName": "feat", "headRefOid": "{}"}}]"#,
                head.trim()
            ),
        )
        .unwrap();
        std::fs::remove_file(base.join("create-args")).unwrap();
        let out = publish_with(&gh, &repo, &req, &Writer::default()).unwrap();
        assert!(!out.committed && !out.created);
        assert_eq!(out.pr_url, "https://github.com/o/r/pull/77");
        assert!(!base.join("create-args").exists(), "no second PR");
    }

    #[test]
    fn publish_without_remote_points_to_merging() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        git(&root, &["init", "-q"]);
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "init"]);
        let repo = Repo::discover(&root).unwrap();
        std::fs::write(root.join("dirty.txt"), "x\n").unwrap();
        let req = PublishRequest {
            path: root.clone(),
            branch: "main".into(),
            base: None,
            title: "t".into(),
            body: String::new(),
        };
        let err = publish_with("/nonexistent/gh", &repo, &req, &Writer::default()).unwrap_err();
        assert!(
            err.contains("no remote") && err.contains("merge locally"),
            "{err}"
        );
        assert!(!repo.status(&root).unwrap().is_clean(), "nothing committed");
    }

    #[test]
    fn anchors_point_at_the_hunk_of_each_logic_change() {
        let patch = parse_patch(
            "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n\
             @@ -1,3 +1,3 @@\n-x\n+y\n@@ -9,3 +9,3 @@\n-x\n+y\n\
             diff --git a/src/b.rs b/src/b.rs\n--- a/src/b.rs\n+++ /dev/null\n\
             @@ -1,3 +0,0 @@\n-z\n",
        )
        .patch;
        let entity = |file: &str, name: &str, change, cosmetic, lines, old_lines| EntityDiff {
            file: file.into(),
            kind: "function".into(),
            name: name.into(),
            change,
            from: None,
            old_file: None,
            cosmetic,
            lines,
            old_lines,
        };
        let entities = [
            entity(
                "src/a.rs",
                "keep",
                ChangeKind::Modified,
                false,
                Some((1, 3)),
                Some((1, 3)),
            ),
            entity(
                "src/a.rs",
                "tidy",
                ChangeKind::Modified,
                true,
                Some((5, 7)),
                Some((5, 7)),
            ),
            entity(
                "src/a.rs",
                "fresh",
                ChangeKind::Added,
                false,
                Some((9, 11)),
                None,
            ),
            entity(
                "src/b.rs",
                "legacy",
                ChangeKind::Deleted,
                false,
                None,
                Some((1, 3)),
            ),
            entity(
                "src/new.rs",
                "untracked",
                ChangeKind::Added,
                false,
                Some((1, 3)),
                None,
            ),
        ];
        assert_eq!(anchors(&patch, &entities), [3, 6, 12]);
    }

    #[test]
    fn anchors_survive_custom_diff_prefixes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["config", "diff.mnemonicPrefix", "true"]);
        std::fs::write(root.join("a.rs"), "fn keep() -> u32 {\n    1\n}\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "init"]);
        std::fs::write(root.join("a.rs"), "fn keep() -> u32 {\n    2\n}\n").unwrap();
        let repo = Repo::discover(&root).unwrap();

        let d = load(&repo, &root, None).unwrap();
        let hunk = d.patch.iter().position(|l| l.starts_with("@@")).unwrap();
        assert_eq!(d.anchors, [hunk], "{:?}", d.patch);
    }

    #[test]
    fn diff_covers_commits_uncommitted_and_untracked_work() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap().join("repo");
        std::fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q"]);
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "init"]);
        git(&root, &["checkout", "-q", "-b", "feat"]);
        std::fs::write(root.join("b.txt"), "b\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "add b"]);
        std::fs::write(root.join("a.txt"), "a2\n").unwrap();
        std::fs::write(root.join("new.txt"), "n\n").unwrap();
        let repo = Repo::discover(&root).unwrap();

        let d = load(&repo, &root, Some("main")).unwrap();
        assert_eq!(d.base, "main");
        assert_eq!(d.commits.len(), 1);
        assert_eq!(d.commits[0].subject, "add b");
        assert_eq!(d.untracked, ["new.txt"]);
        assert_eq!((d.files, d.added, d.removed), (2, 2, 1));
        assert!(!d.is_empty());
        assert!(
            d.semantic
                .files
                .iter()
                .any(|f| f.path == "a.txt" && f.regions > 0),
            "{:?}",
            d.semantic
        );

        let d = load(&repo, &root, None).unwrap();
        assert_eq!(d.base, "HEAD");
        assert_eq!(d.commits, Vec::new());
        assert_eq!(d.files, 1, "only the uncommitted change");

        let d = load(&repo, &root, Some("no-such-ref")).unwrap();
        assert_eq!(d.base, "HEAD", "unusable base falls back to HEAD");
        assert!(!has_remote(&repo));
    }
}

//! The review queue's git side: what a worktree changed relative to its
//! base, and publishing accepted work (commit → push → pull request).
//!
//! Local-only repositories accept by merging instead; see [`crate::merge`].

use std::ops::Range;
use std::path::Path;

use rayon::prelude::*;

use crate::compose::Writer;
use crate::git::{CommitInfo, Repo};
use crate::semantic::{SemanticSummary, SummaryRow};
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
    pub untracked: Vec<String>,
    /// The line diff: merge base → working tree, untracked files as added.
    pub patch: Vec<String>,
    /// `patch` was cut at [`MAX_DIFF_LINES`].
    pub truncated: bool,
    pub files: usize,
    pub added: usize,
    pub removed: usize,
    /// The same changes (untracked files included), entity by entity.
    pub semantic: SemanticSummary,
    /// Where each file's part of `patch` lies, in patch order.
    pub sections: Vec<PatchFile>,
}

/// One file's part of a line diff.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PatchFile {
    pub old_path: String,
    pub path: String,
    /// Its lines in `patch`: header, then hunks.
    pub lines: Range<usize>,
    pub hunks: Vec<PatchHunk>,
}

/// One hunk of a [`PatchFile`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PatchHunk {
    /// Its lines in `patch`, from the `@@` line on.
    pub lines: Range<usize>,
    /// `(start, count)` of the old and the new side.
    pub old: (usize, usize),
    pub new: (usize, usize),
}

/// The part of a line diff one change-summary row covers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Excerpt {
    /// Sorted, non-overlapping ranges of `patch` lines.
    pub ranges: Vec<Range<usize>>,
    /// Total number of lines in `ranges`.
    pub lines: usize,
    /// Sorted `patch` lines inside an entity's own line ranges; empty for a
    /// file.
    pub focus: Vec<usize>,
}

impl Excerpt {
    /// Patch line `index` lies inside the entity.
    pub fn in_focus(&self, index: usize) -> bool {
        self.focus.binary_search(&index).is_ok()
    }

    /// Line of the excerpt (counting through `ranges`) where the focus starts.
    pub fn focus_start(&self) -> Option<usize> {
        let first = *self.focus.first()?;
        self.ranges
            .iter()
            .flat_map(Clone::clone)
            .position(|i| i == first)
    }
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

    // Non-ASCII names come out as they are instead of octal-quoted.
    let mut args = vec![
        "-c",
        "core.quotePath=false",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--find-renames",
        // Whatever `diff.noprefix` / `diff.mnemonicPrefix` say: `sections`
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
    let untracked: Vec<String> = untracked?
        .split('\0')
        .filter(|f| !f.is_empty())
        .map(str::to_owned)
        .collect();
    let mut patch_text = patch_text?;
    let shown = &untracked[..untracked.len().min(semantic::MAX_FILES)];
    let added: Vec<Option<String>> = shown
        .par_iter()
        .map(|file| {
            // Exit status 1 means "differs"; a file git cannot read is left out.
            git.run_accepting(
                [
                    "-c",
                    "core.quotePath=false",
                    "diff",
                    "--no-index",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                    "--",
                    "/dev/null",
                    file,
                ],
                &[1],
            )
            .ok()
        })
        .collect();
    patch_text.extend(added.into_iter().flatten());
    let mut diff = parse_patch(&patch_text);
    diff.truncated |= shown.len() < untracked.len();
    diff.base = label;
    diff.commits = commits?;
    diff.untracked = untracked;
    // A summary that cannot be made never costs the review its line diff.
    diff.semantic = semantic::load(&git, from.as_deref(), &diff.untracked).unwrap_or_else(|e| {
        SemanticSummary {
            unavailable: Some(format!("semantic diff unavailable: {e}")),
            ..SemanticSummary::default()
        }
    });
    Ok(diff)
}

/// A hunk side `(start, count)` touches the line range `(a, b)`.
fn overlaps((start, count): (usize, usize), (a, b): (usize, usize)) -> bool {
    start <= b && a < start + count.max(1)
}

/// The part of `diff.patch` that `row` covers: a file's whole section, or
/// the hunks an entity overlaps (new lines in its file, old lines in its old
/// file) under their files' headers. Empty when `patch` has none of it.
pub fn excerpt(diff: &ReviewDiff, row: SummaryRow) -> Excerpt {
    let summary = &diff.semantic;
    let mut ranges: Vec<Range<usize>> = Vec::new();
    let mut focus = Vec::new();
    match row {
        SummaryRow::File(i) => {
            if let Some(file) = summary.files.get(i) {
                ranges.extend(
                    diff.sections
                        .iter()
                        .filter(|s| s.path == file.path)
                        .map(|s| s.lines.clone()),
                );
            }
        }
        SummaryRow::Entity(i) => {
            if let Some(e) = summary.entities.get(i) {
                let old_file = e.old_file.as_deref().unwrap_or(&e.file);
                for section in &diff.sections {
                    let new = e.lines.filter(|_| section.path == e.file);
                    let old = e.old_lines.filter(|_| section.old_path == old_file);
                    let mut chosen = section.hunks.iter().filter(|h| {
                        new.is_some_and(|r| overlaps(h.new, r))
                            || old.is_some_and(|r| overlaps(h.old, r))
                    });
                    if let Some(first) = chosen.next() {
                        let header_end = section
                            .hunks
                            .first()
                            .map_or(first.lines.start, |h| h.lines.start);
                        ranges.push(section.lines.start..header_end);
                        for hunk in std::iter::once(first).chain(chosen) {
                            ranges.push(hunk.lines.clone());
                            hunk_focus(&diff.patch, hunk, new, old, &mut focus);
                        }
                    }
                }
            }
        }
    }
    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    Excerpt {
        lines: merged.iter().map(ExactSizeIterator::len).sum(),
        ranges: merged,
        focus,
    }
}

/// Add the lines of `hunk` inside an entity to `focus`: added lines by their
/// number in `new`, removed lines by theirs in `old`, context lines by
/// either. Both ranges are 1-based and inclusive.
fn hunk_focus(
    patch: &[String],
    hunk: &PatchHunk,
    new: Option<(usize, usize)>,
    old: Option<(usize, usize)>,
    focus: &mut Vec<usize>,
) {
    let within =
        |n: usize, range: Option<(usize, usize)>| range.is_some_and(|(a, b)| (a..=b).contains(&n));
    let (mut old_line, mut new_line) = (hunk.old.0, hunk.new.0);
    for index in hunk.lines.start + 1..hunk.lines.end {
        let line = patch.get(index).map_or("", String::as_str);
        let (on_old, on_new) = match line.as_bytes().first() {
            Some(b'+') => (false, true),
            Some(b'-') => (true, false),
            // `\ No newline at end of file` belongs to the line before it.
            Some(b'\\') => {
                if focus.last() == Some(&(index - 1)) {
                    focus.push(index);
                }
                continue;
            }
            _ => (true, true),
        };
        if on_old && within(old_line, old) || on_new && within(new_line, new) {
            focus.push(index);
        }
        old_line += usize::from(on_old);
        new_line += usize::from(on_new);
    }
}

/// Both paths of a `diff --git a/x b/y` line (after `diff --git `). Unquoted
/// names with spaces are ambiguous here; the `---`/`+++` lines override it.
fn git_line_paths(paths: &str) -> (String, String) {
    if paths.starts_with('"') {
        let (old, rest) = unquote(paths);
        let new = rest.trim_start().strip_prefix('"').map_or_else(
            || rest.trim_start().to_owned(),
            |_| unquote(rest.trim_start()).0,
        );
        let strip =
            |p: String, prefix: &str| p.strip_prefix(prefix).map_or(p.clone(), str::to_owned);
        return (strip(old, "a/"), strip(new, "b/"));
    }
    let paths = paths.strip_prefix("a/").unwrap_or(paths);
    let (old, new) = paths.rsplit_once(" b/").unwrap_or((paths, paths));
    (old.to_owned(), new.to_owned())
}

/// The path of a `---`/`+++` line (after `--- `), without `prefix`; `None`
/// for `/dev/null`. Git ends a name that has a space with a tab, and quotes
/// names with unusual characters.
fn header_path(text: &str, prefix: &str) -> Option<String> {
    let path = if text.starts_with('"') {
        unquote(text).0
    } else {
        text.strip_suffix('\t').unwrap_or(text).to_owned()
    };
    path.strip_prefix(prefix).map(str::to_owned)
}

/// A C-style quoted name as git writes it (`"caf\303\251"`), decoded, and
/// the text after the closing quote.
fn unquote(text: &str) -> (String, &str) {
    let mut bytes = Vec::new();
    let mut chars = text.char_indices().skip(1);
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return (String::from_utf8_lossy(&bytes).into_owned(), &text[i + 1..]),
            '\\' => match chars.next().map(|(_, c)| c) {
                Some('n') => bytes.push(b'\n'),
                Some('t') => bytes.push(b'\t'),
                Some('r') => bytes.push(b'\r'),
                Some('a') => bytes.push(0x07),
                Some('b') => bytes.push(0x08),
                Some('f') => bytes.push(0x0c),
                Some('v') => bytes.push(0x0b),
                Some(d @ '0'..='7') => {
                    let mut value = d.to_digit(8).unwrap_or(0);
                    for _ in 0..2 {
                        if let Some((_, d)) = chars.next() {
                            value = value * 8 + d.to_digit(8).unwrap_or(0);
                        }
                    }
                    bytes.push(u8::try_from(value).unwrap_or(b'?'));
                }
                Some(other) => {
                    let mut buf = [0; 4];
                    bytes.extend_from_slice(other.encode_utf8(&mut buf).as_bytes());
                }
                None => {}
            },
            other => {
                let mut buf = [0; 4];
                bytes.extend_from_slice(other.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
    (String::from_utf8_lossy(&bytes).into_owned(), "")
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
    diff.sections = sections(&diff.patch);
    diff
}

/// Index `patch` by file and hunk.
fn sections(patch: &[String]) -> Vec<PatchFile> {
    let mut out: Vec<PatchFile> = Vec::new();
    // Paths only come from the header lines before a file's first hunk: a
    // removed line can look like `--- a/…` too.
    let mut in_header = false;
    for (index, line) in patch.iter().enumerate() {
        if let Some(paths) = line.strip_prefix("diff --git ") {
            let (old, new) = git_line_paths(paths);
            if let Some(last) = out.last_mut() {
                last.lines.end = index;
            }
            out.push(PatchFile {
                old_path: old,
                path: new,
                lines: index..index + 1,
                hunks: Vec::new(),
            });
            in_header = true;
            continue;
        }
        let Some(file) = out.last_mut() else {
            continue;
        };
        if let Some(path) = line.strip_prefix("--- ").filter(|_| in_header) {
            if let Some(path) = header_path(path, "a/") {
                file.old_path = path;
            }
        } else if let Some(path) = line.strip_prefix("+++ ").filter(|_| in_header) {
            if let Some(path) = header_path(path, "b/") {
                file.path = path;
            }
        } else if let Some((old, new)) = hunk_ranges(line) {
            in_header = false;
            if let Some(hunk) = file.hunks.last_mut() {
                hunk.lines.end = index;
            }
            file.hunks.push(PatchHunk {
                lines: index..index + 1,
                old,
                new,
            });
        }
    }
    let end = patch.len();
    if let Some(file) = out.last_mut() {
        file.lines.end = end;
    }
    for file in &mut out {
        let file_end = file.lines.end;
        if let Some(hunk) = file.hunks.last_mut() {
            hunk.lines.end = file_end;
        }
    }
    out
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
    use crate::semantic::{ChangeKind, EntityDiff};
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

    /// A modified file with two hunks, a deleted file, a renamed file and a
    /// binary file whose name has a space.
    const INDEXED: &str = "diff --git a/src/a.rs b/src/a.rs
index 1..2 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -1,3 +1,3 @@
-x
+y
 z
@@ -10,4 +10,5 @@
 a
-b
+c
+d
diff --git a/old.rs b/old.rs
deleted file mode 100644
--- a/old.rs
+++ /dev/null
@@ -1,2 +0,0 @@
--- a/looks-like-a-header
-gone
diff --git a/from.rs b/to.rs
similarity index 90%
rename from from.rs
rename to to.rs
--- a/from.rs
+++ b/to.rs
@@ -5,3 +5,3 @@
-p
+q
diff --git a/my logo.png b/my logo.png
Binary files a/my logo.png and b/my logo.png differ
";

    fn indexed() -> ReviewDiff {
        let mut diff = parse_patch(INDEXED);
        let file = |path: &str| semantic::ChangedFile {
            path: path.into(),
            ..semantic::ChangedFile::default()
        };
        diff.semantic.files = vec![
            file("my logo.png"),
            file("old.rs"),
            file("src/a.rs"),
            file("to.rs"),
        ];
        diff
    }

    fn with_entity(mut diff: ReviewDiff, entity: EntityDiff) -> ReviewDiff {
        diff.semantic.entities = vec![entity];
        diff
    }

    fn entity_at(
        file: &str,
        lines: Option<(usize, usize)>,
        old_file: Option<&str>,
        old_lines: Option<(usize, usize)>,
    ) -> EntityDiff {
        EntityDiff {
            file: file.into(),
            kind: "function".into(),
            name: "f".into(),
            change: ChangeKind::Modified,
            from: None,
            old_file: old_file.map(Into::into),
            cosmetic: false,
            lines,
            old_lines,
        }
    }

    #[test]
    fn parse_patch_indexes_files_and_hunks() {
        let d = parse_patch(INDEXED);
        let sections: Vec<_> = d
            .sections
            .iter()
            .map(|s| (s.old_path.as_str(), s.path.as_str(), s.hunks.len()))
            .collect();
        assert_eq!(
            sections,
            [
                ("src/a.rs", "src/a.rs", 2),
                ("old.rs", "old.rs", 1),
                ("from.rs", "to.rs", 1),
                ("my logo.png", "my logo.png", 0),
            ]
        );
        let starts: Vec<usize> = d.sections.iter().map(|s| s.lines.start).collect();
        assert_eq!(starts, [0, 13, 20, 29]);
        let ends: Vec<usize> = d.sections.iter().map(|s| s.lines.end).collect();
        assert_eq!(ends, [13, 20, 29, 31]);
        let a = &d.sections[0];
        assert_eq!(a.hunks[0].lines, 4..8);
        assert_eq!((a.hunks[1].old, a.hunks[1].new), ((10, 4), (10, 5)));
        assert_eq!(a.hunks[1].lines, 8..13);
    }

    #[test]
    // One range is exactly what a file's excerpt is.
    #[allow(clippy::single_range_in_vec_init)]
    fn excerpt_of_a_file_is_its_whole_section() {
        let d = indexed();
        assert_eq!(
            excerpt(&d, SummaryRow::File(2)),
            Excerpt {
                ranges: vec![0..13],
                lines: 13,
                focus: Vec::new(),
            }
        );
        assert_eq!(excerpt(&d, SummaryRow::File(0)).ranges, [29..31]);
    }

    #[test]
    fn excerpt_of_an_entity_is_its_overlapping_hunks_under_the_file_header() {
        let d = with_entity(indexed(), entity_at("src/a.rs", Some((11, 12)), None, None));
        assert_eq!(
            excerpt(&d, SummaryRow::Entity(0)),
            Excerpt {
                ranges: vec![0..4, 8..13],
                lines: 9,
                focus: vec![11, 12],
            }
        );
    }

    #[test]
    fn focus_follows_each_side_of_the_entity() {
        // New lines 10–11: the context line `a` and the added `c`, not `d`.
        let d = with_entity(indexed(), entity_at("src/a.rs", Some((10, 11)), None, None));
        let e = excerpt(&d, SummaryRow::Entity(0));
        assert_eq!(e.focus, [9, 11]);
        assert!(e.in_focus(9) && !e.in_focus(10) && e.in_focus(11) && !e.in_focus(12));
        // Old line 11 only: the removed `b`.
        let d = with_entity(indexed(), entity_at("src/a.rs", None, None, Some((11, 11))));
        assert_eq!(excerpt(&d, SummaryRow::Entity(0)).focus, [10]);
        // Moved across files: the old side in `src/a.rs`, the new in `to.rs`.
        let d = with_entity(
            indexed(),
            entity_at("to.rs", Some((5, 5)), Some("src/a.rs"), Some((1, 1))),
        );
        assert_eq!(excerpt(&d, SummaryRow::Entity(0)).focus, [5, 28]);
    }

    #[test]
    fn focus_start_counts_through_the_shown_ranges() {
        let d = with_entity(indexed(), entity_at("src/a.rs", Some((11, 12)), None, None));
        // Header 0..4 (4 lines), then 8..13: patch line 11 is excerpt line 7.
        assert_eq!(excerpt(&d, SummaryRow::Entity(0)).focus_start(), Some(7));
        assert_eq!(excerpt(&d, SummaryRow::File(2)).focus_start(), None);
    }

    #[test]
    fn no_newline_marker_stays_with_its_line() {
        let mut d = parse_patch(
            "diff --git a/a.rs b/a.rs
--- a/a.rs
+++ b/a.rs
@@ -1,1 +1,1 @@
-x
\\ No newline at end of file
+y
\\ No newline at end of file
",
        );
        d.semantic.entities = vec![entity_at("a.rs", Some((1, 1)), None, None)];
        assert_eq!(excerpt(&d, SummaryRow::Entity(0)).focus, [6, 7]);
    }

    #[test]
    fn moved_entity_shows_both_sides() {
        let d = with_entity(
            indexed(),
            entity_at("to.rs", Some((5, 6)), Some("src/a.rs"), Some((1, 2))),
        );
        assert_eq!(excerpt(&d, SummaryRow::Entity(0)).ranges, [0..8, 20..29]);
    }

    #[test]
    fn deleted_entity_uses_its_old_range() {
        let d = with_entity(indexed(), entity_at("src/a.rs", None, None, Some((10, 12))));
        assert_eq!(excerpt(&d, SummaryRow::Entity(0)).ranges, [0..4, 8..13]);
    }

    #[test]
    fn entity_without_lines_in_the_patch_gives_an_empty_excerpt() {
        let d = with_entity(
            indexed(),
            entity_at("src/none.rs", Some((1, 3)), None, None),
        );
        assert_eq!(excerpt(&d, SummaryRow::Entity(0)), Excerpt::default());
    }

    #[test]
    fn sections_drop_the_tab_git_adds_after_paths_with_spaces() {
        let d = parse_patch(
            "diff --git a/my file.txt b/my file.txt\n--- a/my file.txt\t\n+++ b/my file.txt\t\n\
             @@ -1 +1 @@\n-x\n+y\n",
        );
        assert_eq!(
            (d.sections[0].old_path.as_str(), d.sections[0].path.as_str()),
            ("my file.txt", "my file.txt")
        );
    }

    #[test]
    fn quoted_paths_start_their_own_section() {
        let quoted = r#""a/caf\303\251 \"q\".rs" "b/caf\303\251 \"q\".rs""#;
        let (old, new) = quoted.split_once(' ').unwrap();
        let d = parse_patch(&format!(
            "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-x\n+y\n\
             diff --git {quoted}\n--- {old}\n+++ {new}\n@@ -1 +1 @@\n-x\n+y\n"
        ));
        let sections: Vec<_> = d
            .sections
            .iter()
            .map(|s| (s.path.as_str(), s.hunks.len(), s.lines.clone()))
            .collect();
        assert_eq!(sections, [("a.rs", 1, 0..6), ("café \"q\".rs", 1, 6..12)]);
    }

    #[test]
    fn sections_survive_custom_diff_prefixes() {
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
        assert_eq!(d.sections.len(), 1, "{:?}", d.patch);
        assert_eq!(
            (d.sections[0].path.as_str(), d.sections[0].hunks.len()),
            ("a.rs", 1)
        );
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
        assert_eq!((d.files, d.added, d.removed), (3, 3, 1));
        assert!(
            d.patch.iter().any(|l| l == "+++ b/new.txt"),
            "{:?}",
            d.patch
        );
        assert!(d.patch.iter().any(|l| l == "+n"), "{:?}", d.patch);
        assert_eq!(git(&root, &["diff", "--cached", "--name-only"]).trim(), "");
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
        assert_eq!(d.files, 2, "only the uncommitted and untracked changes");

        let d = load(&repo, &root, Some("no-such-ref")).unwrap();
        assert_eq!(d.base, "HEAD", "unusable base falls back to HEAD");
        assert!(!has_remote(&repo));
    }

    #[test]
    fn spaces_and_non_ascii_paths_resolve_to_their_own_section() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        git(&root, &["init", "-q"]);
        std::fs::write(root.join("a.rs"), "a\n").unwrap();
        std::fs::write(root.join("my file.txt"), "x\n").unwrap();
        std::fs::write(root.join("café.rs"), "c\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "init"]);
        for file in ["a.rs", "my file.txt", "café.rs"] {
            std::fs::write(root.join(file), "changed\n").unwrap();
        }
        std::fs::write(root.join("new file.txt"), "n\n").unwrap();
        std::fs::write(root.join("ñ.txt"), "n\n").unwrap();
        let repo = Repo::discover(&root).unwrap();

        let d = load(&repo, &root, None).unwrap();
        let mut paths: Vec<&str> = d.sections.iter().map(|s| s.path.as_str()).collect();
        paths.sort_unstable();
        assert_eq!(
            paths,
            ["a.rs", "café.rs", "my file.txt", "new file.txt", "ñ.txt"]
        );
        assert!(
            d.sections.iter().all(|s| s.hunks.len() == 1),
            "{:?}",
            d.sections
        );
    }

    #[test]
    fn untracked_line_diffs_are_capped() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        git(&root, &["init", "-q"]);
        std::fs::write(root.join("README"), "r\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "init"]);
        for i in 0..=semantic::MAX_FILES {
            std::fs::write(root.join(format!("f{i:03}.txt")), "x\n").unwrap();
        }
        let repo = Repo::discover(&root).unwrap();

        let d = load(&repo, &root, None).unwrap();
        assert!(d.truncated);
        assert!(d.patch.iter().any(|l| l == "+++ b/f000.txt"));
        let last = format!("+++ b/f{:03}.txt", semantic::MAX_FILES);
        assert!(!d.patch.contains(&last));
    }
}

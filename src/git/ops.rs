//! High-level repository operations built on [`Git`].

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use path_clean::PathClean;

use super::{
    CommitInfo, Git, LOG_FORMAT, StatusSummary, WorktreeInfo, parse_log, parse_status_v2,
    parse_worktree_list,
};
use crate::error::{Error, Result};
use crate::model::WorktreeKey;

/// Branches tried (in order) by [`Repo::default_base`] when `origin/HEAD`
/// is not set.
const DEFAULT_BASE_CANDIDATES: [&str; 4] = ["main", "master", "trunk", "develop"];

/// Validate a branch name with git's `check-ref-format --branch` rules,
/// implemented purely (no process): non-empty; no ASCII control chars,
/// space, `~ ^ : ? * [ \\`; no `..`, `@{`, `//`; not `@`; must not start with
/// `-` or `/`, nor end with `/`, `.` or `.lock`; no component may start with
/// `.` or end with `.lock`. Returns a short human-readable reason on error.
// `.lock` is a ref-name suffix that git compares case-sensitively, not a
// file extension.
#[allow(clippy::case_sensitive_file_extension_comparisons)]
pub fn validate_branch_name(name: &str) -> Result<(), String> {
    const FORBIDDEN: &[char] = &[' ', '~', '^', ':', '?', '*', '[', '\\'];
    let fail = |reason: &str| Err(reason.to_owned());
    if name.is_empty() {
        return fail("branch name is empty");
    }
    if name == "@" || name == "HEAD" {
        return fail("branch name cannot be '@' or 'HEAD'");
    }
    if let Some(c) = name
        .chars()
        .find(|c| c.is_ascii_control() || FORBIDDEN.contains(c))
    {
        return Err(match c {
            ' ' => "branch name cannot contain spaces".to_owned(),
            c if c.is_ascii_control() => "branch name cannot contain control characters".to_owned(),
            c => format!("branch name cannot contain '{c}'"),
        });
    }
    if let Some(seq) = ["..", "@{", "//"]
        .into_iter()
        .find(|seq| name.contains(seq))
    {
        return Err(format!("branch name cannot contain '{seq}'"));
    }
    if name.starts_with('-') {
        return fail("branch name cannot start with '-'");
    }
    if name.starts_with('/') || name.ends_with('/') {
        return fail("branch name cannot start or end with '/'");
    }
    if name.ends_with('.') {
        return fail("branch name cannot end with '.'");
    }
    for component in name.split('/') {
        if component.starts_with('.') {
            return fail("no part of a branch name may start with '.'");
        }
        if component.ends_with(".lock") {
            return fail("no part of a branch name may end with '.lock'");
        }
    }
    Ok(())
}

/// A discovered repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo {
    /// Runner rooted at the main worktree root (or the bare repo dir).
    pub git: Git,
    /// Root of the main worktree (for bare repos: the common dir's parent
    /// if it is named `.git`, else the common dir itself).
    pub root: PathBuf,
    /// Absolute `$GIT_COMMON_DIR` (shared `.git` directory).
    pub common_dir: PathBuf,
    /// Repository display name: file name of `root`.
    pub name: String,
}

/// Request to create a worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewWorktree {
    /// Target checkout directory (must not exist or be empty).
    pub path: PathBuf,
    /// Branch to check out or create.
    pub branch: String,
    /// When true, create `branch` (`git worktree add -b <branch> <path> [<base>]`);
    /// otherwise check out the existing branch (`git worktree add <path> <branch>`).
    pub create_branch: bool,
    /// Start point for a new branch (ignored when `create_branch` is false).
    pub base: Option<String>,
}

impl Repo {
    /// Discover the repository containing `start` (any worktree or subdir).
    /// Uses `git rev-parse --path-format=absolute --git-common-dir` and
    /// `git worktree list` (first record = main worktree root). Returns
    /// [`crate::Error::NotARepo`] if `start` is not inside a repository.
    pub fn discover(start: &Path) -> Result<Self> {
        let probe = Git::new(start);
        let not_a_repo = || Error::NotARepo(start.to_path_buf());
        let common_dir = probe
            .try_run(["rev-parse", "--path-format=absolute", "--git-common-dir"])?
            .map(|out| PathBuf::from(trim_line(&out)))
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(not_a_repo)?;
        let main = parse_worktree_list(&probe.run(["worktree", "list", "--porcelain", "-z"])?)
            .into_iter()
            .next();
        let root = match main {
            Some(main) if !main.is_bare => main.path,
            _ => bare_root(&common_dir),
        };
        let name = root.file_name().map_or_else(
            || root.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        Ok(Self {
            git: Git::new(&root),
            root,
            common_dir,
            name,
        })
    }

    /// `git worktree list --porcelain -z`, with each linked worktree's key
    /// resolved to its admin-dir name by reading
    /// `<common_dir>/worktrees/*/gitdir` (each contains `<worktree>/.git`).
    /// Falls back to the parser's basename key when no admin entry matches.
    /// Comparison should tolerate symlinked paths (e.g. macOS `/var` vs
    /// `/private/var`) by also comparing canonicalized paths when possible.
    pub fn list_worktrees(&self) -> Result<Vec<WorktreeInfo>> {
        let mut list =
            parse_worktree_list(&self.git.run(["worktree", "list", "--porcelain", "-z"])?);
        let admin = self.admin_entries();
        for info in list.iter_mut().filter(|w| !w.is_main) {
            if let Some(name) = match_admin(&admin, &info.path) {
                info.key = WorktreeKey::Linked(name.to_owned());
            }
        }
        Ok(list)
    }

    /// `(admin name, worktree path)` for every `<common_dir>/worktrees/<name>`
    /// with a readable `gitdir` file. Unreadable entries are skipped: callers
    /// fall back to the parser's basename key.
    fn admin_entries(&self) -> Vec<(String, PathBuf)> {
        let Ok(entries) = fs::read_dir(self.common_dir.join("worktrees")) else {
            return Vec::new();
        };
        entries
            .filter_map(std::result::Result::ok)
            .filter_map(|entry| {
                let admin_dir = entry.path();
                let gitdir = fs::read_to_string(admin_dir.join("gitdir")).ok()?;
                // `gitdir` holds `<worktree>/.git`, absolute or (with
                // `worktree.useRelativePaths`) relative to the admin dir.
                let dot_git = admin_dir.join(trim_line(&gitdir)).clean();
                let worktree = dot_git.parent()?.to_path_buf();
                Some((entry.file_name().to_string_lossy().into_owned(), worktree))
            })
            .collect()
    }

    /// `git status --porcelain=v2 --branch -z --untracked-files=normal` in `worktree`.
    pub fn status(&self, worktree: &Path) -> Result<StatusSummary> {
        let out = self.git.at(worktree).run([
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--untracked-files=normal",
        ])?;
        Ok(parse_status_v2(&out))
    }

    /// Last `n` commits of HEAD in `worktree`, newest first. A repository
    /// with an unborn HEAD yields `Ok(vec![])`, not an error.
    pub fn recent_commits(&self, worktree: &Path, n: usize) -> Result<Vec<CommitInfo>> {
        let git = self.git.at(worktree);
        if n == 0
            || git
                .try_run(["rev-parse", "--verify", "-q", "HEAD"])?
                .is_none()
        {
            return Ok(Vec::new());
        }
        self.log(worktree, "HEAD", n)
    }

    /// Up to `n` commits of `revisions` (e.g. `HEAD` or `base..HEAD`),
    /// newest first.
    pub fn log(&self, worktree: &Path, revisions: &str, n: usize) -> Result<Vec<CommitInfo>> {
        let out = self.git.at(worktree).run([
            "log".to_owned(),
            // `log.showSignature` would otherwise mix gpg output into stdout.
            "--no-show-signature".to_owned(),
            format!("--max-count={n}"),
            format!("--format={LOG_FORMAT}"),
            revisions.to_owned(),
            "--".to_owned(),
        ])?;
        Ok(parse_log(&out))
    }

    /// Local branch short names, sorted by most recent commit first
    /// (`git for-each-ref --sort=-committerdate --format=%(refname:short) refs/heads`).
    pub fn local_branches(&self) -> Result<Vec<String>> {
        // `lstrip=2` instead of `refname:short`: the latter turns a branch
        // that shares its name with a tag into `heads/<name>`.
        let out = self.git.run([
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname:lstrip=2)",
            "refs/heads",
        ])?;
        Ok(out
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// True if `refs/heads/<name>` exists.
    pub fn branch_exists(&self, name: &str) -> Result<bool> {
        let refname = format!("refs/heads/{name}");
        Ok(self
            .git
            .try_run(["show-ref", "--verify", "--quiet", &refname])?
            .is_some())
    }

    /// Best guess at the integration branch: `refs/remotes/origin/HEAD`'s
    /// target (as `origin/<x>`), else the first existing of local
    /// `main`, `master`, `trunk`, `develop`, else `None`.
    pub fn default_base(&self) -> Option<String> {
        let origin_head = self
            .git
            .try_run([
                "symbolic-ref",
                "--quiet",
                "--short",
                "refs/remotes/origin/HEAD",
            ])
            .ok()
            .flatten()
            .map(|out| trim_line(&out).to_owned())
            .filter(|s| !s.is_empty());
        origin_head.or_else(|| {
            DEFAULT_BASE_CANDIDATES
                .into_iter()
                .find(|b| self.branch_exists(b).unwrap_or(false))
                .map(str::to_owned)
        })
    }

    /// Create a worktree (creating parent directories of `req.path` first).
    pub fn add_worktree(&self, req: &NewWorktree) -> Result<()> {
        if req.branch.is_empty() {
            return Err(Error::Invalid("branch name is empty".to_owned()));
        }
        if req.create_branch {
            validate_branch_name(&req.branch).map_err(Error::Invalid)?;
        }
        let path = self.root.join(&req.path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }
        let mut args: Vec<OsString> = vec!["worktree".into(), "add".into()];
        if req.create_branch {
            args.extend(["-b".into(), req.branch.clone().into()]);
        }
        // `--` keeps user-supplied paths/refs from being read as options.
        args.extend(["--".into(), path.into_os_string()]);
        if req.create_branch {
            args.extend(
                req.base
                    .iter()
                    .filter(|b| !b.is_empty())
                    .map(OsString::from),
            );
        } else {
            args.push(req.branch.clone().into());
        }
        self.git.run(args).map(drop)
    }

    /// `git worktree remove [--force] <path>`.
    pub fn remove_worktree(&self, path: &Path, force: bool) -> Result<()> {
        let mut args: Vec<OsString> = vec!["worktree".into(), "remove".into()];
        if force {
            args.push("--force".into());
        }
        args.extend(["--".into(), path.into()]);
        self.git.run(args).map(drop)
    }

    /// `git branch -d|-D <name>`.
    pub fn delete_branch(&self, name: &str, force: bool) -> Result<()> {
        let flag = if force { "-D" } else { "-d" };
        self.git.run(["branch", flag, "--", name]).map(drop)
    }

    /// `git worktree prune`.
    pub fn prune(&self) -> Result<()> {
        self.git.run(["worktree", "prune"]).map(drop)
    }

    /// `git worktree lock [--reason <r>] <path>`.
    pub fn lock(&self, path: &Path, reason: Option<&str>) -> Result<()> {
        let mut args: Vec<OsString> = vec!["worktree".into(), "lock".into()];
        if let Some(reason) = reason {
            args.extend(["--reason".into(), reason.into()]);
        }
        args.extend(["--".into(), path.into()]);
        self.git.run(args).map(drop)
    }

    /// `git worktree unlock <path>`.
    pub fn unlock(&self, path: &Path) -> Result<()> {
        let args: [OsString; 4] = ["worktree".into(), "unlock".into(), "--".into(), path.into()];
        self.git.run(args).map(drop)
    }
}

/// Strip one trailing line terminator (git output ends with `\n`), keeping
/// any other whitespace that may legitimately be part of a path.
fn trim_line(s: &str) -> &str {
    let s = s.strip_suffix('\n').unwrap_or(s);
    s.strip_suffix('\r').unwrap_or(s)
}

/// Root of a bare repository: the parent of a common dir named `.git`,
/// otherwise the common dir itself.
fn bare_root(common_dir: &Path) -> PathBuf {
    match common_dir.parent() {
        Some(parent) if common_dir.file_name().is_some_and(|n| n == ".git") => parent.to_path_buf(),
        _ => common_dir.to_path_buf(),
    }
}

/// Find the admin name whose worktree path equals `path`, first literally,
/// then after resolving symlinks (e.g. macOS `/var` → `/private/var`).
fn match_admin<'a>(admin: &'a [(String, PathBuf)], path: &Path) -> Option<&'a str> {
    let literal = path.clean();
    if let Some((name, _)) = admin.iter().find(|(_, p)| *p == literal) {
        return Some(name);
    }
    let resolved = resolve(path);
    admin
        .iter()
        .find(|(_, p)| resolve(p) == resolved)
        .map(|(name, _)| name.as_str())
}

/// Canonicalize `path`, or — if it no longer exists (prunable worktrees) —
/// canonicalize its deepest existing ancestor and re-append the rest.
fn resolve(path: &Path) -> PathBuf {
    let path = path.clean();
    let mut missing = Vec::new();
    let mut current = path.as_path();
    loop {
        if let Ok(real) = fs::canonicalize(current) {
            return missing.iter().rev().fold(real, |acc, part| acc.join(part));
        }
        match (current.parent(), current.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_os_string());
                current = parent;
            }
            _ => return path,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    /// Run git in `dir` with a hermetic identity/config; panics on failure.
    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(["-c", "init.defaultBranch=main", "-C"])
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn commit(dir: &Path, file: &str, msg: &str) {
        fs::write(dir.join(file), msg).unwrap();
        git(dir, &["add", "--", file]);
        git(dir, &["commit", "-q", "-m", msg]);
    }

    /// A temp dir holding `repo/` with one commit on `main`.
    fn setup() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q"]);
        commit(&root, "a.txt", "initial");
        (tmp, root)
    }

    fn real(p: &Path) -> PathBuf {
        fs::canonicalize(p).unwrap()
    }

    fn new_wt(path: PathBuf, branch: &str, create: bool, base: Option<&str>) -> NewWorktree {
        NewWorktree {
            path,
            branch: branch.into(),
            create_branch: create,
            base: base.map(Into::into),
        }
    }

    #[test]
    fn branch_name_validation() {
        for ok in [
            "main",
            "feat/x",
            "a.b",
            "fix-1",
            "user/feat/deep",
            "x@y",
            "ünïcode",
            "a+b",
        ] {
            assert_eq!(validate_branch_name(ok), Ok(()), "{ok}");
        }
        for bad in [
            "", "@", "HEAD", "a b", "a~b", "a^b", "a:b", "a?b", "a*b", "a[b", "a\\b", "a\tb",
            "a\x7fb", "a..b", "a@{b", "a//b", "-x", "/x", "x/", "x.", "x.lock", "a/.b", ".a",
            "a.lock/b",
        ] {
            let err = validate_branch_name(bad).unwrap_err();
            assert!(!err.is_empty(), "{bad:?}");
        }
    }

    #[test]
    fn branch_name_reasons_are_specific() {
        assert!(validate_branch_name("a b").unwrap_err().contains("spaces"));
        assert!(validate_branch_name("a..b").unwrap_err().contains(".."));
        assert!(validate_branch_name("a:b").unwrap_err().contains("':'"));
    }

    #[test]
    fn discover_from_root_and_subdir() {
        let (_tmp, root) = setup();
        fs::create_dir_all(root.join("sub/deeper")).unwrap();
        for start in [root.clone(), root.join("sub/deeper"), root.join(".git")] {
            let repo = Repo::discover(&start).unwrap();
            assert_eq!(real(&repo.root), real(&root), "from {}", start.display());
            assert_eq!(real(&repo.common_dir), real(&root.join(".git")));
            assert!(repo.common_dir.is_absolute());
            assert_eq!(repo.name, "repo");
            assert_eq!(repo.git.dir(), repo.root);
        }
    }

    #[test]
    fn discover_from_linked_worktree() {
        let (tmp, root) = setup();
        let linked = tmp.path().join("other");
        git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                linked.to_str().unwrap(),
                "-b",
                "feat2",
            ],
        );
        fs::create_dir(linked.join("nested")).unwrap();
        let repo = Repo::discover(&linked.join("nested")).unwrap();
        assert_eq!(real(&repo.root), real(&root));
        assert_eq!(real(&repo.common_dir), real(&root.join(".git")));
    }

    #[test]
    fn discover_outside_repo_is_not_a_repo() {
        let tmp = tempfile::tempdir().unwrap();
        match Repo::discover(tmp.path()) {
            Err(Error::NotARepo(p)) => assert_eq!(p, tmp.path()),
            other => panic!("expected NotARepo, got {other:?}"),
        }
        let missing = tmp.path().join("nope");
        assert!(matches!(Repo::discover(&missing), Err(Error::NotARepo(_))));
    }

    #[test]
    fn discover_bare_repo() {
        let (tmp, root) = setup();
        let bare = tmp.path().join("proj.git");
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                "--bare",
                root.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );
        let repo = Repo::discover(&bare).unwrap();
        assert_eq!(real(&repo.root), real(&bare));
        assert_eq!(real(&repo.common_dir), real(&bare));
        assert_eq!(repo.name, "proj.git");

        // Bare repo stored as `<proj>/.git`: root is `<proj>`.
        let proj = tmp.path().join("proj");
        fs::create_dir(&proj).unwrap();
        let dot_git = proj.join(".git");
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                "--bare",
                root.to_str().unwrap(),
                dot_git.to_str().unwrap(),
            ],
        );
        let repo = Repo::discover(&dot_git).unwrap();
        assert_eq!(real(&repo.root), real(&proj));
        assert_eq!(repo.name, "proj");

        // Linked worktrees of a bare repo work and are listed.
        let wt = tmp.path().join("bare-wt");
        let repo = Repo::discover(&bare).unwrap();
        repo.add_worktree(&new_wt(wt.clone(), "feat", true, None))
            .unwrap();
        let from_wt = Repo::discover(&wt).unwrap();
        assert_eq!(real(&from_wt.root), real(&bare));
        let list = from_wt.list_worktrees().unwrap();
        assert_eq!(list.len(), 2);
        assert!(list[0].is_bare && list[0].is_main);
        assert_eq!(list[1].key, WorktreeKey::Linked("bare-wt".into()));
        assert_eq!(list[1].branch.as_deref(), Some("feat"));
    }

    #[test]
    fn list_resolves_admin_names_for_duplicate_basenames() {
        let (tmp, root) = setup();
        let repo = Repo::discover(&root).unwrap();
        let a = tmp.path().join("a/feature");
        let b = tmp.path().join("b/feature");
        repo.add_worktree(&new_wt(a.clone(), "fa", true, None))
            .unwrap();
        repo.add_worktree(&new_wt(b.clone(), "fb", true, Some("main")))
            .unwrap();

        let list = repo.list_worktrees().unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].key, WorktreeKey::Main);
        assert!(list[0].is_main);
        assert_eq!(list[0].branch.as_deref(), Some("main"));

        let admin_of = |path: &Path| {
            let gitfile = fs::read_to_string(path.join(".git")).unwrap();
            let admin = PathBuf::from(gitfile.trim().strip_prefix("gitdir: ").unwrap());
            admin.file_name().unwrap().to_string_lossy().into_owned()
        };
        let by_branch = |b: &str| {
            list.iter()
                .find(|w| w.branch.as_deref() == Some(b))
                .unwrap()
        };
        let (wa, wb) = (by_branch("fa"), by_branch("fb"));
        assert_eq!(wa.key, WorktreeKey::Linked(admin_of(&a)));
        assert_eq!(wb.key, WorktreeKey::Linked(admin_of(&b)));
        assert_ne!(
            wa.key, wb.key,
            "duplicate basenames must get distinct admin keys"
        );
        assert_eq!(real(&wa.path), real(&a));
    }

    #[test]
    fn list_handles_relative_gitdir_paths() {
        let (tmp, root) = setup();
        let first = tmp.path().join("x/dup");
        let second = tmp.path().join("y/dup");
        for (path, br) in [(&first, "r1"), (&second, "r2")] {
            git(
                &root,
                &[
                    "-c",
                    "worktree.useRelativePaths=true",
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    br,
                    path.to_str().unwrap(),
                ],
            );
        }
        let repo = Repo::discover(&root).unwrap();
        let list = repo.list_worktrees().unwrap();
        let keys: Vec<_> = list
            .iter()
            .map(|w| (w.branch.clone().unwrap(), w.key.clone()))
            .collect();
        let r2 = keys.iter().find(|(b, _)| b == "r2").unwrap();
        // The second `dup` gets a disambiguated admin name, not the basename.
        assert_ne!(r2.1, WorktreeKey::Linked("dup".into()), "{keys:?}");
        assert!(fs::metadata(repo.common_dir.join("worktrees").join(r2.1.to_string())).is_ok());
    }

    #[test]
    fn missing_worktree_keeps_admin_key_and_prune_removes_it() {
        let (tmp, root) = setup();
        let repo = Repo::discover(&root).unwrap();
        let one = tmp.path().join("p/gone");
        let two = tmp.path().join("q/gone");
        repo.add_worktree(&new_wt(one, "g1", true, None)).unwrap();
        repo.add_worktree(&new_wt(two.clone(), "g2", true, None))
            .unwrap();
        let key_before = repo.list_worktrees().unwrap()[2].key.clone();
        fs::remove_dir_all(&two).unwrap();

        let list = repo.list_worktrees().unwrap();
        let gone = list
            .iter()
            .find(|w| w.branch.as_deref() == Some("g2"))
            .unwrap();
        assert!(gone.prunable.is_some());
        assert_eq!(gone.key, key_before);

        repo.prune().unwrap();
        let list = repo.list_worktrees().unwrap();
        assert_eq!(list.len(), 2);
        assert!(list.iter().all(|w| w.branch.as_deref() != Some("g2")));
    }

    #[test]
    fn status_counts() {
        let (_tmp, root) = setup();
        commit(&root, "b.txt", "b");
        let repo = Repo::discover(&root).unwrap();
        assert!(repo.status(&root).unwrap().is_clean());

        fs::write(root.join("a.txt"), "changed").unwrap(); // modified
        fs::write(root.join("new file.txt"), "x").unwrap(); // untracked
        fs::write(root.join("c.txt"), "c").unwrap();
        git(&root, &["add", "c.txt"]); // staged
        git(&root, &["mv", "b.txt", "renamed b.txt"]); // staged rename
        fs::write(root.join(".gitignore"), "*.log\n").unwrap(); // untracked
        fs::write(root.join("x.log"), "ignored").unwrap();

        let s = repo.status(&root).unwrap();
        assert_eq!(s.staged, 2, "{s:?}");
        assert_eq!(s.modified, 1);
        assert_eq!(s.untracked, 2);
        assert_eq!(s.conflicted, 0);
        assert_eq!(s.change_count(), 5);
        let rename = s.files.iter().find(|f| f.index == 'R').unwrap();
        assert_eq!(rename.path, "renamed b.txt");
        assert_eq!(rename.orig_path.as_deref(), Some("b.txt"));
        assert!(s.files.iter().all(|f| f.path != "x.log"));
        assert_eq!(s.upstream, None);
    }

    #[test]
    fn status_reports_conflicts_and_upstream() {
        let (tmp, root) = setup();
        git(&root, &["checkout", "-q", "-b", "other"]);
        commit(&root, "a.txt", "theirs");
        git(&root, &["checkout", "-q", "main"]);
        commit(&root, "a.txt", "ours");
        let merge = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
            .arg(&root)
            .args(["merge", "-q", "other"])
            .output()
            .unwrap();
        assert!(!merge.status.success());
        let repo = Repo::discover(&root).unwrap();
        let s = repo.status(&root).unwrap();
        assert_eq!(s.conflicted, 1);
        assert!(s.files[0].is_conflicted());
        git(&root, &["merge", "--abort"]);

        // Upstream / ahead-behind via a clone.
        let clone = tmp.path().join("clone");
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                root.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        commit(&clone, "z.txt", "local");
        let s = repo.status(&clone).unwrap();
        assert_eq!(s.upstream.as_deref(), Some("origin/main"));
        assert_eq!((s.ahead, s.behind), (Some(1), Some(0)));
    }

    #[test]
    fn recent_commits_newest_first_and_unborn() {
        let (tmp, root) = setup();
        commit(&root, "b.txt", "second commit");
        commit(&root, "c.txt", "third commit");
        let repo = Repo::discover(&root).unwrap();
        let commits = repo.recent_commits(&root, 2).unwrap();
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].subject, "third commit");
        assert_eq!(commits[1].subject, "second commit");
        assert_eq!(commits[0].author, "t");
        assert!(commits[0].timestamp > 1_000_000_000);
        let head = git(&root, &["rev-parse", "HEAD"]);
        assert!(
            commits[0].sha.len() >= 4 && head.starts_with(&commits[0].sha),
            "{commits:?}"
        );
        assert_eq!(repo.recent_commits(&root, 50).unwrap().len(), 3);
        assert_eq!(repo.recent_commits(&root, 0).unwrap(), vec![]);

        let empty = tmp.path().join("empty");
        fs::create_dir(&empty).unwrap();
        git(&empty, &["init", "-q"]);
        let repo = Repo::discover(&empty).unwrap();
        assert_eq!(repo.recent_commits(&empty, 10).unwrap(), vec![]);
        let list = repo.list_worktrees().unwrap();
        assert_eq!(list[0].head, None);
        assert_eq!(list[0].branch.as_deref(), Some("main"));
    }

    #[test]
    fn branches_and_default_base() {
        let (tmp, root) = setup();
        let repo = Repo::discover(&root).unwrap();
        assert_eq!(repo.default_base().as_deref(), Some("main"));
        git(&root, &["branch", "-m", "main", "develop"]);
        git(&root, &["branch", "trunk"]);
        assert_eq!(repo.default_base().as_deref(), Some("trunk"));
        git(&root, &["branch", "-m", "trunk", "zzz"]);
        assert_eq!(repo.default_base().as_deref(), Some("develop"));
        git(&root, &["branch", "-m", "develop", "work"]);
        git(&root, &["branch", "-D", "zzz"]);
        assert_eq!(repo.default_base(), None);

        // origin/HEAD wins.
        git(&root, &["branch", "-m", "work", "main"]);
        let clone = tmp.path().join("clone");
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                root.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        let cloned = Repo::discover(&clone).unwrap();
        assert_eq!(cloned.default_base().as_deref(), Some("origin/main"));

        // Branch listing, newest first, tag/branch name clash is not mangled.
        git(&root, &["checkout", "-q", "-b", "newer"]);
        commit(&root, "n.txt", "newer");
        git(&root, &["tag", "main"]);
        let branches = repo.local_branches().unwrap();
        assert_eq!(branches.len(), 2);
        assert!(
            branches.contains(&"main".to_owned()) && branches.contains(&"newer".to_owned()),
            "{branches:?}"
        );
        assert!(repo.branch_exists("newer").unwrap());
        assert!(repo.branch_exists("main").unwrap());
        assert!(!repo.branch_exists("nope").unwrap());
        assert!(!repo.branch_exists("-q").unwrap());
    }

    #[test]
    fn local_branches_sorted_by_commit_date() {
        let (_tmp, root) = setup();
        let at = |date: &str, args: &[&str]| {
            let out = Command::new("git")
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                    "-C",
                ])
                .arg(&root)
                .args(args)
                .env("GIT_COMMITTER_DATE", date)
                .env("GIT_AUTHOR_DATE", date)
                .output()
                .unwrap();
            assert!(out.status.success());
        };
        at("2001-01-01T00:00:00Z", &["checkout", "-q", "-b", "old"]);
        at(
            "2001-01-01T00:00:00Z",
            &["commit", "-q", "--allow-empty", "-m", "old"],
        );
        at("2030-01-01T00:00:00Z", &["checkout", "-q", "-b", "future"]);
        at(
            "2030-01-01T00:00:00Z",
            &["commit", "-q", "--allow-empty", "-m", "future"],
        );
        let repo = Repo::discover(&root).unwrap();
        assert_eq!(repo.local_branches().unwrap(), ["future", "main", "old"]);
    }

    #[test]
    fn add_existing_branch_lock_unlock_remove_delete() {
        let (tmp, root) = setup();
        let repo = Repo::discover(&root).unwrap();
        git(&root, &["branch", "existing"]);
        let path = tmp.path().join("deep/nested/dir/existing wt");
        repo.add_worktree(&new_wt(path.clone(), "existing", false, Some("ignored")))
            .unwrap();
        assert!(path.join("a.txt").exists());

        let find = || {
            repo.list_worktrees()
                .unwrap()
                .into_iter()
                .find(|w| w.branch.as_deref() == Some("existing"))
                .unwrap()
        };
        // git sanitizes the admin name; the key must follow it, not the basename.
        assert_eq!(find().key, WorktreeKey::Linked("existing-wt".into()));
        assert_eq!(find().locked, None);

        repo.lock(&path, Some("on a usb stick")).unwrap();
        assert_eq!(find().locked.as_deref(), Some("on a usb stick"));
        assert!(
            repo.remove_worktree(&path, false).is_err(),
            "locked worktree must not be removed"
        );
        repo.unlock(&path).unwrap();
        repo.lock(&path, None).unwrap();
        assert_eq!(find().locked.as_deref(), Some(""));
        repo.unlock(&path).unwrap();
        assert_eq!(find().locked, None);

        // Dirty worktree needs force.
        fs::write(path.join("dirty.txt"), "x").unwrap();
        let err = repo.remove_worktree(&path, false).unwrap_err();
        assert!(matches!(err, Error::Git { .. }), "{err:?}");
        repo.remove_worktree(&path, true).unwrap();
        assert!(!path.exists());
        assert_eq!(repo.list_worktrees().unwrap().len(), 1);

        repo.delete_branch("existing", false).unwrap();
        assert!(!repo.branch_exists("existing").unwrap());
    }

    #[test]
    fn add_new_branch_from_base_and_delete_unmerged() {
        let (tmp, root) = setup();
        let repo = Repo::discover(&root).unwrap();
        let base_sha = git(&root, &["rev-parse", "HEAD"]).trim().to_owned();
        commit(&root, "later.txt", "later");

        let path = tmp.path().join("wts/new");
        repo.add_worktree(&new_wt(path.clone(), "feat/new", true, Some(&base_sha)))
            .unwrap();
        let wt = repo
            .list_worktrees()
            .unwrap()
            .into_iter()
            .find(|w| w.path.ends_with("new"))
            .unwrap();
        assert_eq!(wt.branch.as_deref(), Some("feat/new"));
        assert_eq!(wt.head.as_deref(), Some(base_sha.as_str()));

        commit(&path, "f.txt", "feature work");
        repo.remove_worktree(&path, false).unwrap();
        assert!(
            repo.delete_branch("feat/new", false).is_err(),
            "unmerged branch needs force"
        );
        repo.delete_branch("feat/new", true).unwrap();
        assert!(!repo.branch_exists("feat/new").unwrap());
    }

    #[test]
    fn add_worktree_rejects_bad_input() {
        let (tmp, root) = setup();
        let repo = Repo::discover(&root).unwrap();
        let path = tmp.path().join("bad");
        let err = repo
            .add_worktree(&new_wt(path.clone(), "bad name", true, None))
            .unwrap_err();
        assert!(matches!(err, Error::Invalid(_)), "{err:?}");
        let err = repo
            .add_worktree(&new_wt(path.clone(), "", false, None))
            .unwrap_err();
        assert!(matches!(err, Error::Invalid(_)), "{err:?}");
        let err = repo
            .add_worktree(&new_wt(path.clone(), "--detach", false, None))
            .unwrap_err();
        assert!(matches!(err, Error::Git { .. }), "{err:?}");
        assert!(matches!(
            repo.delete_branch("-D", false),
            Err(Error::Git { .. })
        ));
        // Existing branch with create_branch=true fails in git, not a panic.
        let err = repo
            .add_worktree(&new_wt(path, "main", true, None))
            .unwrap_err();
        assert!(matches!(err, Error::Git { .. }), "{err:?}");
    }

    #[test]
    fn helpers() {
        assert_eq!(trim_line("a b\n"), "a b");
        assert_eq!(trim_line("x\r\n"), "x");
        assert_eq!(trim_line(" x "), " x ");
        assert_eq!(bare_root(Path::new("/p/.git")), PathBuf::from("/p"));
        assert_eq!(bare_root(Path::new("/p/x.git")), PathBuf::from("/p/x.git"));
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("no/such/dir");
        assert_eq!(resolve(&missing), real(tmp.path()).join("no/such/dir"));
    }
}

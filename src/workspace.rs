//! Blocking façade over one repository: git plumbing + configuration +
//! metadata store. Used directly by the CLI subcommands and by the runtime
//! for startup.

use std::path::{Path, PathBuf};

use crate::config::{self, Config, PathContext};
use crate::error::{Error, Result};
use crate::fuzzy;
use crate::git::{Repo, WorktreeInfo};
use crate::meta::{self, MetaFile, WorktreeMeta};
use crate::model::WorktreeKey;

/// A repository opened for management by `wt`.
#[derive(Debug, Clone)]
pub struct Workspace {
    /// The discovered repository.
    pub repo: Repo,
    /// Effective user configuration.
    pub config: Config,
    /// Location of the metadata file (`$GIT_COMMON_DIR/wt/meta.toml`).
    pub meta_path: PathBuf,
}

/// A worktree together with its stored metadata (default if none).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub info: WorktreeInfo,
    pub meta: WorktreeMeta,
}

impl Entry {
    /// Directory name of the checkout (falls back to the full path).
    pub fn dir_name(&self) -> String {
        dir_name(&self.info.path)
    }

    /// Human-friendly name: branch, else directory name.
    pub fn display_name(&self) -> String {
        self.info.branch.clone().unwrap_or_else(|| self.dir_name())
    }
}

impl Workspace {
    /// Discover the repository containing `start_dir`.
    pub fn open(start_dir: &Path, config: Config) -> Result<Self> {
        let repo = Repo::discover(start_dir)?;
        let meta_path = meta::meta_path(&repo.common_dir);
        Ok(Self {
            repo,
            config,
            meta_path,
        })
    }

    /// Load the metadata file (missing file → empty metadata).
    pub fn load_meta(&self) -> Result<MetaFile> {
        meta::load(&self.meta_path)
    }

    /// Atomically persist the metadata file.
    pub fn save_meta(&self, meta: &MetaFile) -> Result<()> {
        meta::save(&self.meta_path, meta)
    }

    /// Values used to render the worktree path template.
    pub fn path_context(&self) -> PathContext {
        PathContext {
            repo_name: self.repo.name.clone(),
            repo_root: self.repo.root.clone(),
            home: directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf()),
        }
    }

    /// Where a new worktree for `branch` goes according to the configured template.
    pub fn worktree_path_for(&self, branch: &str) -> PathBuf {
        config::render_worktree_path(&self.config.worktree_path, &self.path_context(), branch)
    }

    /// Base ref for new branches: `config.default_base` when non-empty, else
    /// the auto-detected integration branch.
    pub fn default_base(&self) -> Option<String> {
        let configured = self.config.default_base.trim();
        if configured.is_empty() {
            self.repo.default_base()
        } else {
            Some(configured.to_owned())
        }
    }

    /// All worktrees (in `git worktree list` order) paired with their metadata.
    pub fn list_with_meta(&self) -> Result<Vec<Entry>> {
        let meta = self.load_meta()?;
        let infos = self.repo.list_worktrees()?;
        Ok(pair_with_meta(infos, &meta))
    }

    /// Resolve a user query to a worktree. See [`resolve_in`] for the rules;
    /// relative paths are interpreted against `cwd`.
    pub fn resolve(&self, query: &str, cwd: &Path) -> Result<Entry> {
        let entries = self.list_with_meta()?;
        resolve_in(&entries, query, cwd).cloned()
    }

    /// The worktree containing `cwd` (innermost when worktrees are nested).
    pub fn current(&self, cwd: &Path) -> Result<Entry> {
        let entries = self.list_with_meta()?;
        current_in(&entries, cwd).cloned().ok_or_else(|| {
            Error::Invalid(format!(
                "{} is not inside a worktree of {}",
                cwd.display(),
                self.repo.name
            ))
        })
    }

    /// Resolve `query` if given, else the worktree containing `cwd`.
    pub fn resolve_or_current(&self, query: Option<&str>, cwd: &Path) -> Result<Entry> {
        match query {
            Some(q) => self.resolve(q, cwd),
            None => self.current(cwd),
        }
    }
}

/// Pair worktree infos with their metadata (default when none is stored).
pub fn pair_with_meta(infos: Vec<WorktreeInfo>, meta: &MetaFile) -> Vec<Entry> {
    infos
        .into_iter()
        .map(|info| {
            let meta = meta.get_or_default(&info.key);
            Entry { info, meta }
        })
        .collect()
}

/// Last path component as a string (falls back to the whole path).
pub fn dir_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// Canonical form of `path` if it exists, else a lexically cleaned version.
/// Makes comparisons tolerant of symlinks such as macOS `/var` → `/private/var`.
pub fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path_clean::clean(path))
}

/// True if `a` and `b` name the same location (lexically or after
/// canonicalization).
pub fn same_path(a: &Path, b: &Path) -> bool {
    path_clean::clean(a) == path_clean::clean(b) || canonical(a) == canonical(b)
}

/// Key of the worktree checked out at `path`, if any.
pub fn key_for_path<'a>(worktrees: &'a [WorktreeInfo], path: &Path) -> Option<&'a WorktreeInfo> {
    worktrees.iter().find(|w| same_path(&w.path, path))
}

/// Resolve `query` against `entries`. Stages, in order — the first stage with
/// any match decides (several matches in one stage → [`Error::Ambiguous`]):
///
/// 1. exact metadata key (admin-dir name, or `(main)` for the main worktree)
/// 2. exact branch name
/// 3. exact directory name
/// 4. path (absolute, or relative to `cwd`)
/// 5. fuzzy match ([`fuzzy::score`]) over `"<dir name> <branch>"`;
///    the best score wins, a tie for first place is ambiguous
/// 6. the same fuzzy match over `"<dir name> <branch> <purpose>"`. Purposes
///    are long prose that a short query matches loosely, so they are only
///    consulted when no name matches.
///
/// No match at all → [`Error::NoMatch`].
pub fn resolve_in<'a>(entries: &'a [Entry], query: &str, cwd: &Path) -> Result<&'a Entry> {
    let query = query.trim();
    if query.is_empty() {
        return Err(Error::Invalid("empty worktree query".into()));
    }
    let key_matches = |e: &Entry| match &e.info.key {
        WorktreeKey::Main => query == WorktreeKey::Main.to_string(),
        WorktreeKey::Linked(name) => name == query,
    };
    let candidate = cwd.join(query);
    let stages: [&dyn Fn(&Entry) -> bool; 4] = [
        &key_matches,
        &|e| e.info.branch.as_deref() == Some(query),
        &|e| e.info.path.file_name().is_some_and(|n| n == query),
        &|e| same_path(&e.info.path, &candidate),
    ];
    for stage in stages {
        let hits: Vec<&Entry> = entries.iter().filter(|e| stage(e)).collect();
        match hits.as_slice() {
            [] => {}
            [one] => return Ok(one),
            many => return Err(ambiguous(query, many)),
        }
    }
    fuzzy_resolve(entries, query)
}

fn fuzzy_resolve<'a>(entries: &'a [Entry], query: &str) -> Result<&'a Entry> {
    let names = |e: &Entry| {
        format!(
            "{} {}",
            e.dir_name(),
            e.info.branch.as_deref().unwrap_or_default()
        )
    };
    let with_purpose = |e: &Entry| format!("{} {}", names(e), e.meta.purpose);
    let by_name = fuzzy_best(entries, query, names);
    match by_name {
        Err(Error::NoMatch(_)) => fuzzy_best(entries, query, with_purpose),
        decided => decided,
    }
}

/// Best fuzzy match of `query` against `haystack(entry)`.
fn fuzzy_best<'a>(
    entries: &'a [Entry],
    query: &str,
    haystack: impl Fn(&Entry) -> String,
) -> Result<&'a Entry> {
    let mut scored: Vec<(u32, &Entry)> = entries
        .iter()
        .filter_map(|e| fuzzy::score(query, &haystack(e)).map(|s| (s, e)))
        .collect();
    scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    match scored.as_slice() {
        [] => Err(Error::NoMatch(query.to_owned())),
        [(_, best)] => Ok(best),
        [(top, best), (second, _), ..] => {
            if top == second {
                let tied: Vec<&Entry> = scored
                    .iter()
                    .filter(|(s, _)| s == top)
                    .map(|(_, e)| *e)
                    .collect();
                Err(ambiguous(query, &tied))
            } else {
                Ok(best)
            }
        }
    }
}

fn ambiguous(query: &str, hits: &[&Entry]) -> Error {
    Error::Ambiguous {
        query: query.to_owned(),
        candidates: hits.iter().map(|e| e.display_name()).collect(),
    }
}

/// The entry whose path is the longest prefix of `cwd` (canonicalize-tolerant).
pub fn current_in<'a>(entries: &'a [Entry], cwd: &Path) -> Option<&'a Entry> {
    let cwd_variants = [path_clean::clean(cwd), canonical(cwd)];
    entries
        .iter()
        .filter_map(|e| {
            let roots = [path_clean::clean(&e.info.path), canonical(&e.info.path)];
            roots
                .iter()
                .filter(|root| cwd_variants.iter().any(|c| c.starts_with(root)))
                .map(|root| root.components().count())
                .max()
                .map(|depth| (depth, e))
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, e)| e)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(key: WorktreeKey, path: &str, branch: Option<&str>, purpose: &str) -> Entry {
        let is_main = key == WorktreeKey::Main;
        Entry {
            info: WorktreeInfo {
                key,
                path: PathBuf::from(path),
                head: None,
                branch: branch.map(str::to_owned),
                is_main,
                is_bare: false,
                is_detached: branch.is_none(),
                locked: None,
                prunable: None,
            },
            meta: WorktreeMeta {
                purpose: purpose.to_owned(),
                ..WorktreeMeta::default()
            },
        }
    }

    fn fixture() -> Vec<Entry> {
        vec![
            entry(WorktreeKey::Main, "/r/repo", Some("main"), ""),
            entry(
                WorktreeKey::Linked("feat-login".into()),
                "/r/repo.worktrees/feat-login",
                Some("feat/login"),
                "OAuth login flow",
            ),
            entry(
                WorktreeKey::Linked("fix-crash".into()),
                "/r/repo.worktrees/fix-crash",
                Some("fix/crash"),
                "Crash on startup",
            ),
            entry(
                WorktreeKey::Linked("scratch1".into()),
                "/r/other/scratch",
                None,
                "experiments",
            ),
        ]
    }

    fn resolve_name(es: &[Entry], query: &str, cwd: &str) -> String {
        resolve_in(es, query, Path::new(cwd))
            .map_or_else(|e| format!("ERR {e}"), Entry::display_name)
    }

    #[test]
    fn resolves_by_key() {
        let es = fixture();
        assert_eq!(resolve_name(&es, "feat-login", "/"), "feat/login");
        assert_eq!(resolve_name(&es, "(main)", "/"), "main");
        assert_eq!(resolve_name(&es, "scratch1", "/"), "scratch");
    }

    #[test]
    fn resolves_by_branch() {
        let es = fixture();
        assert_eq!(resolve_name(&es, "fix/crash", "/"), "fix/crash");
        assert_eq!(resolve_name(&es, "main", "/"), "main");
    }

    #[test]
    fn resolves_by_dir_name() {
        let es = fixture();
        assert_eq!(resolve_name(&es, "scratch", "/"), "scratch");
        assert_eq!(resolve_name(&es, "repo", "/"), "main");
    }

    #[test]
    fn resolves_by_absolute_and_relative_path() {
        let es = fixture();
        assert_eq!(
            resolve_name(&es, "/r/repo.worktrees/fix-crash/", "/"),
            "fix/crash"
        );
        assert_eq!(resolve_name(&es, "../other/scratch", "/r/repo"), "scratch");
        assert_eq!(resolve_name(&es, ".", "/r/repo"), "main");
    }

    #[test]
    fn ambiguous_exact_stage() {
        let mut es = fixture();
        es.push(entry(
            WorktreeKey::Linked("x".into()),
            "/elsewhere/scratch",
            Some("other"),
            "",
        ));
        let err = resolve_in(&es, "scratch", Path::new("/")).unwrap_err();
        assert!(
            matches!(err, Error::Ambiguous { ref candidates, .. } if candidates.len() == 2),
            "{err}"
        );
    }

    #[test]
    fn empty_query_is_invalid() {
        let es = fixture();
        assert!(matches!(
            resolve_in(&es, "  ", Path::new("/")),
            Err(Error::Invalid(_))
        ));
    }

    #[test]
    fn fuzzy_by_purpose_and_name() {
        let es = fixture();
        assert_eq!(resolve_name(&es, "oauth", "/"), "feat/login");
        assert_eq!(resolve_name(&es, "crsh", "/"), "fix/crash");
        assert_eq!(resolve_name(&es, "experim", "/"), "scratch");
    }

    #[test]
    fn fuzzy_prefers_names_over_purpose() {
        let es = vec![
            entry(
                WorktreeKey::Linked("a".into()),
                "/x/docs",
                Some("docs"),
                "rework the authentication flow",
            ),
            entry(
                WorktreeKey::Linked("b".into()),
                "/x/auth",
                Some("feat/auth"),
                "",
            ),
        ];
        // "auth" is in both haystacks; the branch/dir name wins.
        assert_eq!(resolve_name(&es, "auth", "/"), "feat/auth");
        // Purpose is still searched when no name matches.
        assert_eq!(resolve_name(&es, "rework", "/"), "docs");
    }

    #[test]
    fn fuzzy_no_match() {
        let es = fixture();
        assert!(matches!(
            resolve_in(&es, "zzzqqq", Path::new("/")),
            Err(Error::NoMatch(_))
        ));
    }

    #[test]
    fn fuzzy_tie_is_ambiguous() {
        let es = vec![
            entry(WorktreeKey::Linked("a".into()), "/x/alpha-one", None, ""),
            entry(WorktreeKey::Linked("b".into()), "/x/alpha-two", None, ""),
        ];
        assert!(matches!(
            resolve_in(&es, "alpha", Path::new("/")),
            Err(Error::Ambiguous { .. })
        ));
    }

    #[test]
    fn current_picks_longest_prefix() {
        let mut es = fixture();
        es.push(entry(
            WorktreeKey::Linked("nested".into()),
            "/r/repo/.wt/nested",
            Some("nested"),
            "",
        ));
        let cur = |p: &str| current_in(&es, Path::new(p)).map(Entry::display_name);
        assert_eq!(cur("/r/repo/src/lib").as_deref(), Some("main"));
        assert_eq!(cur("/r/repo/.wt/nested/a").as_deref(), Some("nested"));
        assert_eq!(
            cur("/r/repo.worktrees/fix-crash").as_deref(),
            Some("fix/crash")
        );
        assert_eq!(cur("/nowhere"), None);
        // `/r/repo.worktrees` must not count as being inside `/r/repo`.
        assert_eq!(cur("/r/repo.worktrees"), None);
    }

    #[test]
    fn same_path_is_lexical_and_canonical() {
        assert!(same_path(Path::new("/a/b/../c"), Path::new("/a/c")));
        assert!(!same_path(Path::new("/a/b"), Path::new("/a/c")));
        let dir = tempfile::tempdir().unwrap();
        let canon = std::fs::canonicalize(dir.path()).unwrap();
        assert!(same_path(dir.path(), &canon));
    }

    #[test]
    fn dir_name_falls_back_to_path() {
        assert_eq!(dir_name(Path::new("/a/b")), "b");
        assert_eq!(dir_name(Path::new("/")), "/");
    }

    #[test]
    fn pair_with_meta_defaults_missing() {
        let mut meta = MetaFile::default();
        meta.upsert(
            &WorktreeKey::Linked("feat-login".into()),
            WorktreeMeta {
                purpose: "p".into(),
                ..WorktreeMeta::default()
            },
            1,
        );
        let infos: Vec<WorktreeInfo> = fixture().into_iter().map(|e| e.info).collect();
        let paired = pair_with_meta(infos, &meta);
        assert_eq!(paired[0].meta.purpose, "");
        assert_eq!(paired[1].meta.purpose, "p");
    }
}

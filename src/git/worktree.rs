//! Parsing of `git worktree list --porcelain -z`.

use std::path::PathBuf;

use crate::model::WorktreeKey;

/// One entry of `git worktree list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeInfo {
    /// Metadata key. The parser sets `Main` for the first record and
    /// `Linked(<basename of path>)` for the others; [`super::Repo::list_worktrees`]
    /// then replaces linked keys with the true admin-dir names.
    pub key: WorktreeKey,
    pub path: PathBuf,
    /// Full commit sha of HEAD; `None` for bare entries or unborn HEAD
    /// (all-zero sha).
    pub head: Option<String>,
    /// Short branch name (`refs/heads/` stripped), `None` if detached/bare.
    pub branch: Option<String>,
    /// True for the first record (the main worktree).
    pub is_main: bool,
    pub is_bare: bool,
    pub is_detached: bool,
    /// `Some(reason)` if locked; reason may be empty.
    pub locked: Option<String>,
    /// `Some(reason)` if git reports the worktree as prunable.
    pub prunable: Option<String>,
}

impl WorktreeInfo {
    /// Whether there is a working directory to run git status, a shell or
    /// Claude in (neither bare nor prunable).
    pub fn has_checkout(&self) -> bool {
        !self.is_bare && self.prunable.is_none()
    }

    /// A record for `path` with every attribute unset; `index` is the
    /// record's position in the listing (0 = main worktree).
    fn new(path: PathBuf, index: usize) -> Self {
        let is_main = index == 0;
        let key = if is_main {
            WorktreeKey::Main
        } else {
            WorktreeKey::Linked(basename(&path))
        };
        Self {
            key,
            path,
            head: None,
            branch: None,
            is_main,
            is_bare: false,
            is_detached: false,
            locked: None,
            prunable: None,
        }
    }

    /// Apply one `key [value]` attribute line.
    fn apply(&mut self, key: &str, value: &str) {
        match key {
            "HEAD" => self.head = non_null_sha(value),
            "branch" => self.branch = Some(short_branch(value)),
            "bare" => self.is_bare = true,
            "detached" => self.is_detached = true,
            "locked" => self.locked = Some(value.to_owned()),
            "prunable" => self.prunable = Some(value.to_owned()),
            _ => {}
        }
    }
}

/// `Some(sha)` unless `sha` is empty or the all-zero (unborn) id.
fn non_null_sha(sha: &str) -> Option<String> {
    (!sha.is_empty() && !sha.bytes().all(|b| b == b'0')).then(|| sha.to_owned())
}

/// Branch ref with `refs/heads/` stripped (other refs kept verbatim).
fn short_branch(refname: &str) -> String {
    refname
        .strip_prefix("refs/heads/")
        .unwrap_or(refname)
        .to_owned()
}

/// Last path component, falling back to the whole path (e.g. for `/`).
fn basename(path: &std::path::Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// Parse NUL-delimited porcelain output (`git worktree list --porcelain -z`).
///
/// Format: each attribute is a NUL-terminated `"key value"` or bare `"key"`
/// field; records are terminated by an extra empty field (i.e. `\0\0`).
/// Known keys: `worktree <path>`, `HEAD <sha>`, `branch <ref>`, `bare`,
/// `detached`, `locked [reason]`, `prunable [reason]`. Unknown keys are
/// ignored. Robust to a missing trailing terminator and to empty input
/// (returns an empty vec).
pub fn parse_worktree_list(porcelain_z: &str) -> Vec<WorktreeInfo> {
    let mut out = Vec::new();
    let mut current: Option<WorktreeInfo> = None;
    for field in porcelain_z.split('\0') {
        if field.is_empty() {
            out.extend(current.take());
            continue;
        }
        let (key, value) = field.split_once(' ').unwrap_or((field, ""));
        if key == "worktree" {
            out.extend(current.take());
            current = Some(WorktreeInfo::new(PathBuf::from(value), out.len()));
        } else if let Some(info) = current.as_mut() {
            info.apply(key, value);
        }
    }
    out.extend(current);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "1234567890abcdef1234567890abcdef12345678";

    #[test]
    fn empty_input_yields_nothing() {
        assert_eq!(parse_worktree_list(""), Vec::<WorktreeInfo>::new());
        assert_eq!(parse_worktree_list("\0"), Vec::<WorktreeInfo>::new());
        assert_eq!(parse_worktree_list("\0\0\0"), Vec::<WorktreeInfo>::new());
    }

    #[test]
    fn parses_main_and_linked_records() {
        let input = format!(
            "worktree /repo\0HEAD {SHA}\0branch refs/heads/main\0\0\
             worktree /wt/feature x\0HEAD {SHA}\0branch refs/heads/feat/x\0\0"
        );
        let list = parse_worktree_list(&input);
        assert_eq!(list.len(), 2);

        let main = &list[0];
        assert_eq!(main.key, WorktreeKey::Main);
        assert!(main.is_main);
        assert_eq!(main.path, PathBuf::from("/repo"));
        assert_eq!(main.head.as_deref(), Some(SHA));
        assert_eq!(main.branch.as_deref(), Some("main"));
        assert!(!main.is_bare && !main.is_detached);
        assert_eq!(main.locked, None);
        assert_eq!(main.prunable, None);

        let linked = &list[1];
        assert_eq!(linked.key, WorktreeKey::Linked("feature x".into()));
        assert!(!linked.is_main);
        assert_eq!(linked.path, PathBuf::from("/wt/feature x"));
        assert_eq!(linked.branch.as_deref(), Some("feat/x"));
    }

    #[test]
    fn parses_bare_detached_locked_prunable() {
        let input = format!(
            "worktree /repo.git\0bare\0\0\
             worktree /wt/a\0HEAD {SHA}\0detached\0locked\0\0\
             worktree /wt/b\0HEAD {SHA}\0branch refs/heads/b\0locked on usb drive\0prunable gitdir file points to non-existent location\0\0"
        );
        let list = parse_worktree_list(&input);
        assert_eq!(list.len(), 3);

        assert!(list[0].is_bare);
        assert_eq!(list[0].head, None);
        assert_eq!(list[0].branch, None);

        assert!(list[1].is_detached);
        assert_eq!(list[1].branch, None);
        assert_eq!(list[1].locked.as_deref(), Some(""));
        assert_eq!(list[1].prunable, None);

        assert_eq!(list[2].locked.as_deref(), Some("on usb drive"));
        assert_eq!(
            list[2].prunable.as_deref(),
            Some("gitdir file points to non-existent location")
        );
    }

    #[test]
    fn unborn_head_is_none() {
        let input = "worktree /repo\0HEAD 0000000000000000000000000000000000000000\0branch refs/heads/main\0\0";
        let list = parse_worktree_list(input);
        assert_eq!(list[0].head, None);
        assert_eq!(list[0].branch.as_deref(), Some("main"));
    }

    #[test]
    fn tolerates_missing_trailing_terminator() {
        let input = format!(
            "worktree /repo\0HEAD {SHA}\0branch refs/heads/main\0\0worktree /wt/x\0HEAD {SHA}\0detached"
        );
        let list = parse_worktree_list(&input);
        assert_eq!(list.len(), 2);
        assert!(list[1].is_detached);
        assert_eq!(list[1].key, WorktreeKey::Linked("x".into()));
    }

    #[test]
    fn ignores_unknown_keys_and_orphan_attributes() {
        let input = format!("HEAD {SHA}\0worktree /repo\0future-key some value\0HEAD {SHA}\0\0");
        let list = parse_worktree_list(&input);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].path, PathBuf::from("/repo"));
        assert_eq!(list[0].head.as_deref(), Some(SHA));
    }

    #[test]
    fn paths_with_newlines_and_spaces_survive() {
        let input = "worktree /repo\0\0worktree /wt/odd\nname with  spaces\0detached\0\0";
        let list = parse_worktree_list(input);
        assert_eq!(list[1].path, PathBuf::from("/wt/odd\nname with  spaces"));
        assert_eq!(
            list[1].key,
            WorktreeKey::Linked("odd\nname with  spaces".into())
        );
    }

    #[test]
    fn non_heads_branch_ref_is_kept_verbatim() {
        let input = "worktree /repo\0branch refs/remotes/origin/x\0\0";
        assert_eq!(
            parse_worktree_list(input)[0].branch.as_deref(),
            Some("refs/remotes/origin/x")
        );
    }

    #[test]
    fn root_path_key_falls_back_to_display() {
        let input = "worktree /repo\0\0worktree /\0\0";
        assert_eq!(
            parse_worktree_list(input)[1].key,
            WorktreeKey::Linked("/".into())
        );
    }
}

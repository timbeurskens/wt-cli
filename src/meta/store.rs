//! Loading/saving `meta.toml`.

use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;

use super::MetaFile;
use crate::error::{Error, Result};

/// Comment header written at the top of every saved `meta.toml`.
const HEADER: &str =
    "# Managed by wt \u{2014} per-worktree purpose & status. Safe to edit by hand.\n\n";

/// `<common_dir>/wt/meta.toml`.
pub fn meta_path(common_dir: &Path) -> PathBuf {
    common_dir.join("wt").join("meta.toml")
}

/// Load the metadata file; a missing file yields `MetaFile::default()`.
/// Parse errors are returned (never silently discard user data).
pub fn load(path: &Path) -> Result<MetaFile> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(MetaFile::default()),
        Err(e) => return Err(Error::io(path, e)),
    };
    toml::from_str(&text).map_err(|source| Error::TomlDe {
        path: path.to_owned(),
        source,
    })
}

/// Atomically write the metadata file: create the parent directory, write a
/// `tempfile::NamedTempFile` in the same directory, `sync_all`, then
/// `persist` it over `path`.
/// Prepends a short `# Managed by wt` comment header.
pub fn save(path: &Path, meta: &MetaFile) -> Result<()> {
    let body = toml::to_string_pretty(meta)?;
    let dir = parent_dir(path);
    std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;

    let mut tmp = NamedTempFile::new_in(dir).map_err(|e| Error::io(dir, e))?;
    let write = |file: &mut NamedTempFile| -> std::io::Result<()> {
        file.write_all(HEADER.as_bytes())?;
        file.write_all(body.as_bytes())?;
        file.as_file().sync_all()
    };
    write(&mut tmp).map_err(|e| Error::io(tmp.path(), e))?;
    tmp.persist(path).map_err(|e| Error::io(path, e.error))?;
    Ok(())
}

/// Directory that will contain `path` (`.` for a bare file name).
fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::{WorkState, WorktreeMeta};
    use crate::model::WorktreeKey;

    #[test]
    fn meta_path_is_under_wt_dir() {
        assert_eq!(
            meta_path(Path::new("/r/.git")),
            Path::new("/r/.git/wt/meta.toml")
        );
    }

    #[test]
    fn missing_file_loads_default() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = load(&dir.path().join("nope/meta.toml")).unwrap();
        assert_eq!(loaded, MetaFile::default());
    }

    #[test]
    fn parse_error_is_reported_not_swallowed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("meta.toml");
        std::fs::write(&path, "this is = = not toml").unwrap();
        match load(&path) {
            Err(Error::TomlDe { path: p, .. }) => assert_eq!(p, path),
            other => panic!("expected TomlDe, got {other:?}"),
        }
    }

    #[test]
    fn wrong_type_is_a_parse_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("meta.toml");
        std::fs::write(&path, "[worktrees.a]\nstate = \"bogus\"\n").unwrap();
        assert!(matches!(load(&path), Err(Error::TomlDe { .. })));
    }

    #[test]
    fn save_creates_dirs_writes_header_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = meta_path(dir.path());
        let mut meta = MetaFile::default();
        meta.upsert(
            &WorktreeKey::Linked("feat".into()),
            WorktreeMeta {
                purpose: "Build \"quoted\" thing".into(),
                state: WorkState::Blocked,
                tags: vec!["a".into()],
                notes: "multi\nline\n".into(),
                ..WorktreeMeta::default()
            },
            42,
        );
        meta.entry(&WorktreeKey::Main, 1).purpose = "trunk".into();
        save(&path, &meta).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# Managed by wt"), "{text}");
        assert_eq!(load(&path).unwrap(), meta);

        // Overwrite works and leaves no temp files behind.
        meta.worktrees.clear();
        save(&path, &meta).unwrap();
        assert_eq!(load(&path).unwrap(), meta);
        let entries: Vec<_> = std::fs::read_dir(path.parent().unwrap()).unwrap().collect();
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn hand_edited_file_with_unknown_fields_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("meta.toml");
        std::fs::write(
            &path,
            "# my notes\n[worktrees.x]\npurpose = \"p\"\nfuture = 1\n",
        )
        .unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.worktrees["x"].purpose, "p");
    }

    #[test]
    fn parent_dir_of_bare_name_is_cwd() {
        assert_eq!(parent_dir(Path::new("meta.toml")), Path::new("."));
        assert_eq!(parent_dir(Path::new("a/meta.toml")), Path::new("a"));
    }
}

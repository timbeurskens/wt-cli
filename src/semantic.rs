//! Entity-level change summaries: which functions, types and sections a
//! worktree changed, computed with [sem-core](https://crates.io/crates/sem-core).
//!
//! sem-core's types stay inside this module; the rest of `wt` sees only
//! [`SemanticSummary`].

use std::panic::AssertUnwindSafe;
use std::sync::LazyLock;

use rayon::prelude::*;
use sem_core::git::types::{FileChange, FileStatus};
use sem_core::model::change::ChangeType as SemChange;
use sem_core::parser::differ::{DiffResult, compute_semantic_diff};
use sem_core::parser::plugins::create_default_registry;
use sem_core::parser::registry::ParserRegistry;
use serde::Serialize;

use crate::git::Git;

/// How an entity changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
    /// Same entity, other file or other parent in the same file.
    Moved,
    /// Same entity, other name.
    Renamed,
    /// Same entity, other position in its file.
    Reordered,
}

/// One changed function, type, section, ….
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EntityDiff {
    pub file: String,
    /// `function`, `struct`, `heading`, `top-level`, ….
    pub kind: String,
    pub name: String,
    pub change: ChangeKind,
    /// Old name of a renamed entity, old file of a moved one.
    pub from: Option<String>,
    /// File the old version lives in, when the entity moved to another file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_file: Option<String>,
    /// Only formatting or comments changed.
    pub cosmetic: bool,
    /// 1-based line range in the new version (`None` once deleted).
    pub lines: Option<(usize, usize)>,
    /// 1-based line range in the old version (`None` when added).
    pub old_lines: Option<(usize, usize)>,
}

/// One changed file of a change summary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ChangedFile {
    pub path: String,
    pub untracked: bool,
    /// Why the file was not split into entities: `binary`, `too large`, ….
    pub not_analysed: Option<String>,
    /// Changed regions outside entities (lockfiles, plain text).
    pub regions: usize,
}

impl ChangedFile {
    /// `untracked`, `binary`, `not analysed (too large)`, joined by ` · `.
    pub fn label(&self) -> Option<String> {
        let reason = self.not_analysed.as_deref().map(|r| {
            if r == "binary" {
                r.to_owned()
            } else {
                format!("not analysed ({r})")
            }
        });
        let parts: Vec<String> = self
            .untracked
            .then(|| "untracked".to_owned())
            .into_iter()
            .chain(reason)
            .collect();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

/// Everything that changed, entity by entity.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SemanticSummary {
    /// Sorted by file, then by line.
    pub entities: Vec<EntityDiff>,
    /// Every changed file, sorted by path.
    pub files: Vec<ChangedFile>,
    /// Why no entities could be computed at all.
    pub unavailable: Option<String>,
}

/// The changes of one file, see [`SemanticSummary::by_file`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileGroup<'a> {
    pub file: &'a ChangedFile,
    pub entities: &'a [EntityDiff],
}

/// What a [`SummaryRow`] points at, stable across reloads of the summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowId {
    File(String),
    Entity {
        file: String,
        kind: String,
        name: String,
    },
}

/// A selectable line of a change summary: indices into
/// [`SemanticSummary::files`] and [`SemanticSummary::entities`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryRow {
    File(usize),
    Entity(usize),
}

/// Entity counts by kind of change.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub added: usize,
    pub modified: usize,
    pub deleted: usize,
    /// Moved, renamed and reordered.
    pub moved: usize,
    /// Changes to formatting or comments only.
    pub cosmetic: usize,
}

impl SemanticSummary {
    /// No entities and no changed files.
    pub fn is_empty(&self) -> bool {
        self.entities.is_empty() && self.files.is_empty()
    }

    /// One group per changed file, in file order, with its entities.
    pub fn by_file(&self) -> Vec<FileGroup<'_>> {
        self.files
            .iter()
            .map(|file| FileGroup {
                file,
                entities: &self.entities[self.entities_of(&file.path)],
            })
            .collect()
    }

    /// Where `path`'s entities are in `entities` (sorted by file).
    fn entities_of(&self, path: &str) -> std::ops::Range<usize> {
        let start = self.entities.partition_point(|e| e.file.as_str() < path);
        let len = self.entities[start..]
            .iter()
            .take_while(|e| e.file == path)
            .count();
        start..start + len
    }

    /// Every file row followed by its entity rows, in [`Self::by_file`] order.
    pub fn rows(&self) -> Vec<SummaryRow> {
        let mut rows = Vec::new();
        for (i, file) in self.files.iter().enumerate() {
            rows.push(SummaryRow::File(i));
            rows.extend(self.entities_of(&file.path).map(SummaryRow::Entity));
        }
        rows
    }

    /// The identity of `row`, to find it again in a reloaded summary.
    pub fn row_id(&self, row: SummaryRow) -> RowId {
        match row {
            SummaryRow::File(i) => RowId::File(self.files[i].path.clone()),
            SummaryRow::Entity(i) => {
                let e = &self.entities[i];
                RowId::Entity {
                    file: e.file.clone(),
                    kind: e.kind.clone(),
                    name: e.name.clone(),
                }
            }
        }
    }

    /// Index into [`Self::rows`] of the row `id` names, if it is still there.
    pub fn find_row(&self, id: &RowId) -> Option<usize> {
        self.rows().into_iter().position(|row| match (row, id) {
            (SummaryRow::File(i), RowId::File(path)) => self.files[i].path == *path,
            (SummaryRow::Entity(i), RowId::Entity { file, kind, name }) => {
                let e = &self.entities[i];
                e.file == *file && e.kind == *kind && e.name == *name
            }
            _ => false,
        })
    }

    pub fn counts(&self) -> Counts {
        let mut counts = Counts::default();
        for entity in &self.entities {
            match entity.change {
                ChangeKind::Added => counts.added += 1,
                ChangeKind::Modified => counts.modified += 1,
                ChangeKind::Deleted => counts.deleted += 1,
                ChangeKind::Moved | ChangeKind::Renamed | ChangeKind::Reordered => {
                    counts.moved += 1;
                }
            }
            counts.cosmetic += usize::from(entity.cosmetic);
        }
        counts
    }
}

impl EntityDiff {
    /// `+`, `~`, `−`, `→` or `↕`.
    pub fn glyph(&self) -> &'static str {
        match self.change {
            ChangeKind::Added => "+",
            ChangeKind::Modified => "~",
            ChangeKind::Deleted => "−",
            ChangeKind::Moved | ChangeKind::Renamed => "→",
            ChangeKind::Reordered => "↕",
        }
    }

    /// `L12–40` (`L12` for one line), from the new range, else the old one.
    pub fn lines_label(&self) -> Option<String> {
        self.lines.or(self.old_lines).map(|(start, end)| {
            if start == end {
                format!("L{start}")
            } else {
                format!("L{start}–{end}")
            }
        })
    }
}

/// At most this many files are analysed per summary.
pub const MAX_FILES: usize = 200;
/// Larger files (either version) are not analysed.
pub const MAX_FILE_BYTES: usize = 512 * 1024;

/// Entity-level diff of the worktree `git` points at: `from` (a commit) →
/// working tree, plus the `untracked` files as added. Without `from` there
/// is nothing to compare against and the summary is empty.
pub fn load(git: &Git, from: Option<&str>, untracked: &[String]) -> crate::Result<SemanticSummary> {
    let Some(from) = from else {
        return Ok(SemanticSummary::default());
    };
    let listing = git.run([
        "diff",
        "--name-status",
        "-z",
        "--find-renames",
        "--no-ext-diff",
        "--no-textconv",
        from,
        "--",
    ])?;
    let mut files = parse_name_status(&listing);
    files.extend(
        untracked
            .iter()
            .map(|path| (FileStatus::Added, None, path.clone())),
    );
    let over: Vec<(String, String)> = files
        .split_off(MAX_FILES.min(files.len()))
        .into_iter()
        .map(|(_, _, path)| (path, format!("over the {MAX_FILES}-file limit")))
        .collect();

    let read: Vec<Result<FileChange, (String, String)>> = files
        .into_par_iter()
        .map(|(status, old, path)| read_change(git, from, status, old, path))
        .collect();
    let mut changes = Vec::new();
    let mut refused = Vec::new();
    for change in read {
        match change {
            Ok(change) => changes.push(change),
            Err(refusal) => refused.push(refusal),
        }
    }
    let mut summary = summarize(&changes);
    summary.files.extend(
        refused
            .into_iter()
            .chain(over)
            .map(|(path, reason)| ChangedFile {
                path,
                not_analysed: Some(reason),
                ..ChangedFile::default()
            }),
    );
    for file in &mut summary.files {
        file.untracked = untracked.contains(&file.path);
    }
    summary.files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(summary)
}

/// `(status, old path, path)` from `git diff --name-status -z`.
fn parse_name_status(listing: &str) -> Vec<(FileStatus, Option<String>, String)> {
    let mut fields = listing.split('\0').filter(|f| !f.is_empty());
    let mut files = Vec::new();
    while let Some(status) = fields.next() {
        let entry = match status.as_bytes().first() {
            Some(b'R') => fields
                .next()
                .zip(fields.next())
                .map(|(old, new)| (FileStatus::Renamed, Some(old.to_owned()), new.to_owned())),
            // A copy leaves its source alone: the copy is new.
            Some(b'C') => fields
                .nth(1)
                .map(|new| (FileStatus::Added, None, new.to_owned())),
            Some(b'A') => fields
                .next()
                .map(|p| (FileStatus::Added, None, p.to_owned())),
            Some(b'D') => fields
                .next()
                .map(|p| (FileStatus::Deleted, None, p.to_owned())),
            _ => fields
                .next()
                .map(|p| (FileStatus::Modified, None, p.to_owned())),
        };
        files.extend(entry);
    }
    files
}

/// Both versions of one file, or its path and why it is not analysed.
fn read_change(
    git: &Git,
    from: &str,
    status: FileStatus,
    old: Option<String>,
    path: String,
) -> Result<FileChange, (String, String)> {
    let refuse = |reason: String| (path.clone(), reason);
    let before = if status == FileStatus::Added {
        None
    } else {
        let spec = format!("{from}:{}", old.as_deref().unwrap_or(&path));
        let text = git
            .run(["cat-file", "blob", &spec])
            .map_err(|e| refuse(e.to_string()))?;
        if text.len() > MAX_FILE_BYTES {
            return Err(refuse("too large".into()));
        }
        // Git::run decodes lossily: a replacement character means binary.
        if text.contains(['\0', '\u{FFFD}']) {
            return Err(refuse("binary".into()));
        }
        Some(text)
    };
    let after = if status == FileStatus::Deleted {
        None
    } else {
        let full = git.dir().join(&path);
        if !std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_file()) {
            return Err(refuse("not a file".into()));
        }
        let bytes = std::fs::read(&full).map_err(|e| refuse(e.to_string()))?;
        if bytes.len() > MAX_FILE_BYTES {
            return Err(refuse("too large".into()));
        }
        match String::from_utf8(bytes) {
            Ok(text) if !text.contains('\0') => Some(text),
            _ => return Err(refuse("binary".into())),
        }
    };
    Ok(FileChange {
        file_path: path,
        status,
        old_file_path: old,
        before_content: before,
        after_content: after,
    })
}

/// sem's parsers; building them is not free, and they are `Sync`.
static REGISTRY: LazyLock<ParserRegistry> = LazyLock::new(create_default_registry);

/// Entity-level diff of `changes`.
pub fn summarize(changes: &[FileChange]) -> SemanticSummary {
    summarize_with(changes, |c| compute_semantic_diff(c, &REGISTRY, None, None))
}

fn summarize_with(
    changes: &[FileChange],
    differ: impl FnOnce(&[FileChange]) -> DiffResult,
) -> SemanticSummary {
    // sem-core guards its parsers, not all of its matching: a panic there
    // must not take the review (or the TUI) down with it.
    let mut summary = SemanticSummary {
        files: changes
            .iter()
            .map(|c| ChangedFile {
                path: c.file_path.clone(),
                ..ChangedFile::default()
            })
            .collect(),
        ..SemanticSummary::default()
    };
    summary.files.sort_by(|a, b| a.path.cmp(&b.path));
    let Ok(diff) = std::panic::catch_unwind(AssertUnwindSafe(|| differ(changes))) else {
        summary.unavailable = Some("semantic diff unavailable: sem-core panicked".into());
        return summary;
    };
    for change in diff.changes {
        // Blank lines and comments between items.
        if change.entity_type == "orphan" && change.structural_change == Some(false) {
            continue;
        }
        if change.entity_type == "chunk" {
            if let Some(file) = summary
                .files
                .iter_mut()
                .find(|f| f.path == change.file_path)
            {
                file.regions += 1;
            }
            continue;
        }
        // sem reports renames and moves even when the code changed too; a
        // review must not present such an edit as "only moved".
        let edited = match change.change_type {
            SemChange::Renamed => match (&change.before_content, &change.old_entity_name) {
                (Some(before), Some(old)) => {
                    Some(before.replace(old.as_str(), &change.entity_name)) != change.after_content
                }
                _ => false,
            },
            _ => change.before_content != change.after_content,
        };
        let old_file = matches!(change.change_type, SemChange::Moved)
            .then(|| change.old_file_path.clone())
            .flatten()
            .filter(|old| *old != change.file_path);
        let (kind, from) = match change.change_type {
            SemChange::Added => (ChangeKind::Added, None),
            SemChange::Modified => (ChangeKind::Modified, None),
            SemChange::Deleted => (ChangeKind::Deleted, None),
            SemChange::Renamed if edited => (ChangeKind::Modified, change.old_entity_name.clone()),
            SemChange::Renamed => (ChangeKind::Renamed, change.old_entity_name.clone()),
            SemChange::Reordered if edited => (ChangeKind::Modified, None),
            SemChange::Reordered => (ChangeKind::Reordered, None),
            SemChange::Moved => match change.old_file_path.clone() {
                Some(old) if old != change.file_path => {
                    let kind = if edited {
                        ChangeKind::Modified
                    } else {
                        ChangeKind::Moved
                    };
                    (kind, Some(old))
                }
                // Within the file, sem calls an entity moved whenever its
                // parent's id changed — e.g. once a second `impl App` block
                // exists, or lines shift above one of two such blocks
                // (`impl::App@L9`). What matters is whether its code changed…
                _ if edited => (ChangeKind::Modified, None),
                // …or whether it really went to another parent.
                _ => {
                    let old_parent = change
                        .old_parent_id
                        .as_deref()
                        .and_then(|id| id.rsplit("::").next())
                        .map(|p| p.split('@').next().unwrap_or(p));
                    if old_parent == change.parent_name.as_deref() {
                        continue;
                    }
                    (ChangeKind::Moved, old_parent.map(str::to_owned))
                }
            },
        };
        let old_lines = change.old_start_line.zip(change.old_end_line);
        summary.entities.push(EntityDiff {
            kind: if change.entity_type == "orphan" {
                "top-level".to_owned()
            } else {
                change.entity_type
            },
            name: change.entity_name,
            file: change.file_path,
            change: kind,
            from,
            old_file,
            cosmetic: change.structural_change == Some(false),
            // For deletions sem repeats the old range here.
            lines: (kind != ChangeKind::Deleted).then_some((change.start_line, change.end_line)),
            old_lines,
        });
    }
    summary.entities.sort_by(|a, b| {
        (&a.file, a.lines.or(a.old_lines)).cmp(&(&b.file, b.lines.or(b.old_lines)))
    });
    summary
}

#[cfg(test)]
mod tests {
    use std::fmt::Write;
    use std::path::PathBuf;

    use super::*;
    use crate::testutil::git;

    fn change(
        path: &str,
        old: Option<&str>,
        before: Option<&str>,
        after: Option<&str>,
    ) -> FileChange {
        let status = match (old, before, after) {
            (Some(_), _, _) => FileStatus::Renamed,
            (None, None, _) => FileStatus::Added,
            (None, _, None) => FileStatus::Deleted,
            _ => FileStatus::Modified,
        };
        FileChange {
            file_path: path.into(),
            status,
            old_file_path: old.map(Into::into),
            before_content: before.map(Into::into),
            after_content: after.map(Into::into),
        }
    }

    fn entity(
        change: ChangeKind,
        lines: Option<(usize, usize)>,
        old_lines: Option<(usize, usize)>,
    ) -> EntityDiff {
        EntityDiff {
            file: "src/a.rs".into(),
            kind: "function".into(),
            name: "f".into(),
            change,
            from: None,
            old_file: None,
            cosmetic: false,
            lines,
            old_lines,
        }
    }

    #[test]
    fn rust_functions_are_reported_with_format_only_edits_marked() {
        let s = summarize(&[change(
            "src/a.rs",
            None,
            Some(
                "fn keep() -> u32 {\n    1\n}\n\nfn tidy() -> u32 {\n    2\n}\n\nfn gone() -> u32 {\n    3\n}\n",
            ),
            Some(
                "fn keep() -> u32 {\n    10\n}\n\nfn tidy() -> u32 {\n        2\n}\n\nfn fresh() -> bool {\n    true\n}\n",
            ),
        )]);
        let rows: Vec<_> = s
            .entities
            .iter()
            .map(|e| (e.name.as_str(), e.change, e.cosmetic, e.lines))
            .collect();
        assert_eq!(
            rows,
            [
                ("keep", ChangeKind::Modified, false, Some((1, 3))),
                ("tidy", ChangeKind::Modified, true, Some((5, 7))),
                ("fresh", ChangeKind::Added, false, Some((9, 11))),
                ("gone", ChangeKind::Deleted, false, None),
            ]
        );
        assert_eq!(s.entities[3].old_lines, Some((9, 11)));
        assert_eq!(
            s.counts(),
            Counts {
                added: 1,
                modified: 2,
                deleted: 1,
                moved: 0,
                cosmetic: 1
            }
        );
    }

    #[test]
    fn a_second_impl_block_neither_hides_edits_nor_reports_untouched_methods() {
        let before = "struct App;\n\nimpl App {\n    fn same(&self) -> u32 {\n        1\n    }\n\n    fn edited(&self) -> u32 {\n        2\n    }\n}\n";
        let after = "struct App;\n\nimpl App {\n    fn added(&self) -> u32 {\n        0\n    }\n}\n\nimpl App {\n    fn same(&self) -> u32 {\n        1\n    }\n\n    fn edited(&self) -> u32 {\n        20\n    }\n}\n";
        let s = summarize(&[change("src/app.rs", None, Some(before), Some(after))]);
        let rows: Vec<_> = s
            .entities
            .iter()
            .filter(|e| e.kind == "function")
            .map(|e| (e.name.as_str(), e.change))
            .collect();
        assert_eq!(
            rows,
            [
                ("added", ChangeKind::Added),
                ("edited", ChangeKind::Modified)
            ],
            "{:#?}",
            s.entities
        );
    }

    #[test]
    fn shifting_existing_duplicate_parents_reports_nothing() {
        let body = "struct App;\n\nimpl App {\n    fn a(&self) -> u32 {\n        1\n    }\n}\n\nimpl App {\n    fn b(&self) -> u32 {\n        2\n    }\n}\n";
        let s = summarize(&[change(
            "src/app.rs",
            None,
            Some(body),
            Some(&format!("use std::fmt;\n\n{body}")),
        )]);
        assert!(
            s.entities.iter().all(|e| e.kind != "function"),
            "{:#?}",
            s.entities
        );
    }

    #[test]
    fn renames_and_moves_that_also_edit_are_modified() {
        let s = summarize(&[
            change(
                "src/a.rs",
                None,
                Some(
                    "fn alpha(z: u32) -> u32 {\n    let a = z + 1;\n    let b = a * 2;\n    let c = b - 3;\n    let d = c / 5;\n    d + a + b\n}\n",
                ),
                Some(
                    "fn beta(z: u32) -> u32 {\n    let a = z + 1;\n    let b = a * 2;\n    let c = b - 4;\n    let d = c / 5;\n    d + a + b\n}\n",
                ),
            ),
            change(
                "src/b.rs",
                None,
                Some("fn gamma(z: u32) -> u32 {\n    z * 7\n}\n"),
                Some("fn delta(z: u32) -> u32 {\n    z * 7\n}\n"),
            ),
            change(
                "src/to.rs",
                Some("src/from.rs"),
                Some("fn kept() -> u32 {\n    1\n}\n\nfn tuned() -> u32 {\n    2\n}\n"),
                Some("fn kept() -> u32 {\n    1\n}\n\nfn tuned() -> u32 {\n    3\n}\n"),
            ),
        ]);
        let rows: Vec<_> = s
            .entities
            .iter()
            .map(|e| (e.name.as_str(), e.change, e.from.as_deref()))
            .collect();
        assert_eq!(
            rows,
            [
                ("beta", ChangeKind::Modified, Some("alpha")),
                ("delta", ChangeKind::Renamed, Some("gamma")),
                ("kept", ChangeKind::Moved, Some("src/from.rs")),
                ("tuned", ChangeKind::Modified, Some("src/from.rs")),
            ]
        );
    }

    #[test]
    fn blank_lines_and_comments_between_items_are_not_listed() {
        let s = summarize(&[change(
            "src/new.rs",
            None,
            None,
            Some("use std::fmt;\n\n/// One.\nfn one() {}\n\n// gap\n\nfn two() {}\n"),
        )]);
        assert!(
            s.entities
                .iter()
                .all(|e| !(e.kind == "top-level" && e.cosmetic)),
            "{:#?}",
            s.entities
        );
        assert!(s.entities.iter().any(|e| e.name == "two"));
    }

    #[test]
    fn a_panicking_differ_becomes_a_note() {
        let s = summarize_with(&[change("a.rs", None, Some("x\n"), Some("y\n"))], |_| {
            panic!("boom")
        });
        assert_eq!(
            s.unavailable.as_deref(),
            Some("semantic diff unavailable: sem-core panicked")
        );
        assert_eq!(s.entities, []);
        let files: Vec<_> = s.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(files, ["a.rs"]);
    }

    #[test]
    fn renamed_file_reports_moved_entities_with_their_origin() {
        let body = "fn same() -> i32 {\n    7\n}\n";
        let s = summarize(&[change(
            "src/to.rs",
            Some("src/from.rs"),
            Some(body),
            Some(body),
        )]);
        assert_eq!(s.entities[0].change, ChangeKind::Moved);
        assert_eq!(s.entities[0].from.as_deref(), Some("src/from.rs"));
        assert_eq!(s.entities[0].glyph(), "→");
    }

    #[test]
    fn chunks_collapse_into_regions_per_file() {
        let before = (0..60).fold(String::new(), |mut s, i| {
            let _ = write!(s, "[[package]]\nname = \"p{i}\"\nversion = \"1.0.0\"\n\n");
            s
        });
        let after = before
            .replace("p3\"\nversion = \"1.0.0", "p3\"\nversion = \"1.0.1")
            .replace("p50\"\nversion = \"1.0.0", "p50\"\nversion = \"2.0.0");
        let s = summarize(&[
            change("Cargo.lock", None, Some(&before), Some(&after)),
            change("notes.txt", None, Some("hello\n"), Some("world\n")),
        ]);
        assert_eq!(s.entities, []);
        let regions: Vec<_> = s
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.regions))
            .collect();
        assert_eq!(regions, [("Cargo.lock", 2), ("notes.txt", 1)]);
        assert!(!s.is_empty());
        assert!(SemanticSummary::default().is_empty());
    }

    fn repo() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        git(&root, &["init", "-q"]);
        (tmp, root)
    }

    #[test]
    fn load_covers_committed_uncommitted_renamed_untracked_and_binary_files() {
        let (_tmp, root) = repo();
        let keep = |n: u32| format!("fn keep() -> u32 {{\n    {n}\n}}\n");
        let gone = "\nfn gone() -> u32 {\n    3\n}\n";
        std::fs::write(root.join("src/lib.rs"), keep(1) + gone).unwrap();
        std::fs::write(root.join("src/from.rs"), "fn same() -> i32 {\n    7\n}\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "init"]);
        git(&root, &["checkout", "-q", "-b", "feat"]);
        std::fs::write(root.join("src/lib.rs"), keep(2) + gone).unwrap();
        git(&root, &["mv", "src/from.rs", "src/to.rs"]);
        git(&root, &["commit", "-q", "-am", "work"]);
        std::fs::write(root.join("src/lib.rs"), keep(2)).unwrap();
        std::fs::write(
            root.join("src/new.rs"),
            "pub struct Token {\n    pub value: String,\n}\n",
        )
        .unwrap();
        std::fs::write(root.join("logo.png"), [0x89, b'P', b'N', b'G', 0, 1]).unwrap();

        let mb = git(&root, &["merge-base", "main", "HEAD"]);
        let s = load(
            &Git::new(&root),
            Some(mb.trim()),
            &["logo.png".into(), "src/new.rs".into()],
        )
        .unwrap();
        let rows: Vec<_> = s
            .entities
            .iter()
            .map(|e| (e.file.as_str(), e.name.as_str(), e.change))
            .collect();
        assert_eq!(
            rows,
            [
                ("src/lib.rs", "keep", ChangeKind::Modified),
                ("src/lib.rs", "gone", ChangeKind::Deleted),
                ("src/new.rs", "Token", ChangeKind::Added),
                ("src/to.rs", "same", ChangeKind::Moved),
            ]
        );
        let files: Vec<_> = s
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.label()))
            .collect();
        assert_eq!(
            files,
            [
                ("logo.png", Some("untracked · binary".into())),
                ("src/lib.rs", None),
                ("src/new.rs", Some("untracked".into())),
                ("src/to.rs", None),
            ]
        );
        assert_eq!(s.entities[3].old_file.as_deref(), Some("src/from.rs"));
    }

    #[test]
    fn without_a_base_the_summary_is_empty() {
        let (_tmp, root) = repo();
        std::fs::write(root.join("src/a.py"), "def f():\n    pass\n").unwrap();
        assert_eq!(
            load(&Git::new(&root), None, &["src/a.py".into()]).unwrap(),
            SemanticSummary::default()
        );
    }

    #[test]
    fn files_over_the_cap_are_noted_not_analysed() {
        let (_tmp, root) = repo();
        std::fs::write(root.join("README.md"), "# r\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "init"]);
        let untracked: Vec<String> = (0..MAX_FILES + 5)
            .map(|i| {
                let name = format!("f{i:03}.py");
                std::fs::write(root.join(&name), "def f():\n    pass\n").unwrap();
                name
            })
            .collect();
        let s = load(&Git::new(&root), Some("HEAD"), &untracked).unwrap();
        assert_eq!(s.entities.len(), MAX_FILES);
        assert_eq!(s.files.len(), MAX_FILES + 5);
        for file in &s.files[MAX_FILES..] {
            assert_eq!(
                file.not_analysed.as_deref(),
                Some("over the 200-file limit")
            );
        }
    }

    #[test]
    fn by_file_follows_the_file_list() {
        let at = |file: &str| EntityDiff {
            file: file.into(),
            ..entity(ChangeKind::Modified, Some((1, 1)), None)
        };
        let file = |path: &str, regions| ChangedFile {
            path: path.into(),
            regions,
            ..ChangedFile::default()
        };
        let s = SemanticSummary {
            entities: vec![at("a.rs"), at("a.rs"), at("b.rs")],
            files: vec![file("Cargo.lock", 3), file("a.rs", 0), file("b.rs", 1)],
            unavailable: None,
        };
        let groups: Vec<_> = s
            .by_file()
            .iter()
            .map(|g| (g.file.path.as_str(), g.entities.len(), g.file.regions))
            .collect();
        assert_eq!(
            groups,
            [("Cargo.lock", 0, 3), ("a.rs", 2, 0), ("b.rs", 1, 1)]
        );
        assert_eq!(
            s.rows(),
            [
                SummaryRow::File(0),
                SummaryRow::File(1),
                SummaryRow::Entity(0),
                SummaryRow::Entity(1),
                SummaryRow::File(2),
                SummaryRow::Entity(2),
            ]
        );
    }

    #[test]
    fn row_ids_find_their_row_again() {
        let at = |file: &str, name: &str| EntityDiff {
            file: file.into(),
            name: name.into(),
            ..entity(ChangeKind::Modified, Some((1, 1)), None)
        };
        let file = |path: &str| ChangedFile {
            path: path.into(),
            ..ChangedFile::default()
        };
        let s = SemanticSummary {
            entities: vec![at("a.rs", "f"), at("a.rs", "g")],
            files: vec![file("a.rs"), file("b.rs")],
            unavailable: None,
        };
        for (i, row) in s.rows().into_iter().enumerate() {
            assert_eq!(s.find_row(&s.row_id(row)), Some(i));
        }
        assert_eq!(
            s.row_id(SummaryRow::Entity(1)),
            RowId::Entity {
                file: "a.rs".into(),
                kind: "function".into(),
                name: "g".into()
            }
        );
        assert_eq!(s.find_row(&RowId::File("gone.rs".into())), None);
    }

    #[test]
    fn changed_file_labels() {
        let file = |untracked, reason: Option<&str>| ChangedFile {
            path: "x".into(),
            untracked,
            not_analysed: reason.map(Into::into),
            regions: 0,
        };
        assert_eq!(file(true, None).label().as_deref(), Some("untracked"));
        assert_eq!(
            file(false, Some("binary")).label().as_deref(),
            Some("binary")
        );
        assert_eq!(
            file(false, Some("too large")).label().as_deref(),
            Some("not analysed (too large)")
        );
        assert_eq!(
            file(true, Some("binary")).label().as_deref(),
            Some("untracked · binary")
        );
        assert_eq!(file(false, None).label(), None);
    }

    #[test]
    fn labels() {
        let modified = entity(ChangeKind::Modified, Some((1, 3)), Some((1, 2)));
        assert_eq!(modified.lines_label().as_deref(), Some("L1–3"));
        assert_eq!(
            entity(ChangeKind::Added, Some((4, 4)), None)
                .lines_label()
                .as_deref(),
            Some("L4")
        );
        assert_eq!(
            entity(ChangeKind::Deleted, None, Some((9, 11)))
                .lines_label()
                .as_deref(),
            Some("L9–11")
        );
        let glyphs: Vec<_> = [
            ChangeKind::Added,
            ChangeKind::Modified,
            ChangeKind::Deleted,
            ChangeKind::Moved,
            ChangeKind::Renamed,
            ChangeKind::Reordered,
        ]
        .into_iter()
        .map(|c| entity(c, None, None).glyph())
        .collect();
        assert_eq!(glyphs, ["+", "~", "−", "→", "→", "↕"]);
    }
}

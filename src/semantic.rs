//! Entity-level change summaries: which functions, types and sections a
//! worktree changed, computed with [sem-core](https://crates.io/crates/sem-core).
//!
//! sem-core's types stay inside this module; the rest of `wt` sees only
//! [`SemanticSummary`].

use std::sync::LazyLock;

use sem_core::git::types::FileChange;
use sem_core::model::change::ChangeType as SemChange;
use sem_core::parser::differ::compute_semantic_diff;
use sem_core::parser::plugins::create_default_registry;
use sem_core::parser::registry::ParserRegistry;
use serde::Serialize;

/// How an entity changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
    /// Same entity, other file.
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
    /// Only formatting or comments changed.
    pub cosmetic: bool,
    /// 1-based line range in the new version (`None` once deleted).
    pub lines: Option<(usize, usize)>,
    /// 1-based line range in the old version (`None` when added).
    pub old_lines: Option<(usize, usize)>,
}

/// Changed regions of a file without entities (lockfiles, plain text).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Regions {
    pub file: String,
    pub count: usize,
}

/// Everything that changed, entity by entity.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SemanticSummary {
    /// Sorted by file, then by line.
    pub entities: Vec<EntityDiff>,
    pub regions: Vec<Regions>,
    /// Files that were not analysed, with the reason.
    pub skipped: Vec<String>,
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
    /// No entities and no changed regions (skipped files do not count).
    pub fn is_empty(&self) -> bool {
        self.entities.is_empty() && self.regions.is_empty()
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

/// sem's parsers; building them is not free, and they are `Sync`.
static REGISTRY: LazyLock<ParserRegistry> = LazyLock::new(create_default_registry);

/// Entity-level diff of `changes`.
pub fn summarize(changes: &[FileChange]) -> SemanticSummary {
    let diff = compute_semantic_diff(changes, &REGISTRY, None, None);
    let mut summary = SemanticSummary::default();
    for change in diff.changes {
        if change.entity_type == "chunk" {
            match summary
                .regions
                .iter_mut()
                .find(|r| r.file == change.file_path)
            {
                Some(regions) => regions.count += 1,
                None => summary.regions.push(Regions {
                    file: change.file_path,
                    count: 1,
                }),
            }
            continue;
        }
        let kind = match change.change_type {
            SemChange::Added => ChangeKind::Added,
            SemChange::Modified => ChangeKind::Modified,
            SemChange::Deleted => ChangeKind::Deleted,
            SemChange::Moved => ChangeKind::Moved,
            SemChange::Renamed => ChangeKind::Renamed,
            SemChange::Reordered => ChangeKind::Reordered,
        };
        let from = match kind {
            ChangeKind::Renamed => change.old_entity_name,
            ChangeKind::Moved => change.old_file_path,
            _ => None,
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

    use sem_core::git::types::FileStatus;

    use super::*;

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
        assert_eq!(
            s.regions,
            [
                Regions {
                    file: "Cargo.lock".into(),
                    count: 2
                },
                Regions {
                    file: "notes.txt".into(),
                    count: 1
                },
            ]
        );
        assert!(!s.is_empty());
        assert!(SemanticSummary::default().is_empty());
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

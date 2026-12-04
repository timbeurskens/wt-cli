//! Metadata data model (serde).

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::model::WorktreeKey;

/// Workflow state of a worktree. Ordered by "attention priority" for the
/// smart sort (`Active` first … `Done` last) — the declaration order *is*
/// that order (derive `Ord`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum WorkState {
    #[default]
    Active,
    Review,
    Blocked,
    Planned,
    Paused,
    Done,
}

impl WorkState {
    /// All states in declaration order.
    pub const ALL: [Self; 6] = [
        Self::Active,
        Self::Review,
        Self::Blocked,
        Self::Planned,
        Self::Paused,
        Self::Done,
    ];

    /// Lowercase identifier (same as serde form), e.g. `"review"`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Review => "review",
            Self::Blocked => "blocked",
            Self::Planned => "planned",
            Self::Paused => "paused",
            Self::Done => "done",
        }
    }

    /// Single-glyph icon for compact display.
    pub fn icon(self) -> &'static str {
        match self {
            Self::Active => "●",
            Self::Review => "◎",
            Self::Blocked => "✖",
            Self::Planned => "○",
            Self::Paused => "‖",
            Self::Done => "✔",
        }
    }

    /// Next state in `ALL`, wrapping.
    #[must_use]
    pub fn next(self) -> Self {
        let i = Self::ALL.iter().position(|s| *s == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }

    /// Previous state in `ALL`, wrapping.
    #[must_use]
    pub fn prev(self) -> Self {
        let i = Self::ALL.iter().position(|s| *s == self).unwrap_or(0);
        Self::ALL[(i + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

impl fmt::Display for WorkState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for WorkState {
    type Err = String;

    /// Case-insensitive; accepts unique prefixes (`"rev"` → Review).
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let needle = s.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return Err(format!("empty state; valid states: {}", valid_states()));
        }
        if let Some(exact) = Self::ALL.into_iter().find(|st| st.as_str() == needle) {
            return Ok(exact);
        }
        let candidates: Vec<Self> = Self::ALL
            .into_iter()
            .filter(|st| st.as_str().starts_with(&needle))
            .collect();
        match candidates.as_slice() {
            [single] => Ok(*single),
            [] => Err(format!(
                "unknown state '{}'; valid states: {}",
                s.trim(),
                valid_states()
            )),
            many => {
                let names: Vec<&str> = many.iter().map(|st| st.as_str()).collect();
                Err(format!(
                    "ambiguous state '{}' (could be {}); valid states: {}",
                    s.trim(),
                    names.join(", "),
                    valid_states()
                ))
            }
        }
    }
}

/// Comma-separated list of every state name, for error messages.
fn valid_states() -> String {
    WorkState::ALL.map(WorkState::as_str).join(", ")
}

/// User-maintained metadata of one worktree. Every field has a default so
/// old/partial files always deserialize; empty fields are not serialized.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorktreeMeta {
    /// One-line description of why this worktree exists.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub purpose: String,
    pub state: WorkState,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Free-form multi-line notes.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub notes: String,
    /// Issue / PR / ticket URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// Pinned worktrees sort to the top in the smart sort.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// Unix seconds when wt first recorded metadata for this worktree.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
    /// Unix seconds of the last metadata change.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
    /// Set when `wt` merged this worktree's branch into another worktree.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merged: Option<MergeRecord>,
}

/// A local merge performed by `wt merge` / the TUI.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MergeRecord {
    /// Branch the work was merged into.
    pub into: String,
    /// This worktree's branch that was merged (empty in records written
    /// before it was kept). Cleanup ignores the record once the worktree
    /// has another branch checked out.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub branch: String,
    /// Commit of this worktree's branch that was merged. Cleanup deletes the
    /// branch only while it still points here (a squash merge leaves no
    /// ancestry for git to check).
    pub head: String,
    /// Unix seconds of the merge.
    pub at: i64,
}

/// Parse a comma/whitespace separated tag list: trims, drops empties,
/// strips a leading '#', de-duplicates preserving first occurrence.
pub fn parse_tags(input: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    input
        .split(|c: char| c == ',' || c.is_whitespace())
        .map(|raw| raw.strip_prefix('#').unwrap_or(raw).trim())
        .filter(|tag| !tag.is_empty())
        .filter(|tag| seen.insert(*tag))
        .map(str::to_owned)
        .collect()
}

/// Root of `meta.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MetaFile {
    /// Schema version, currently 1.
    pub version: u32,
    /// Metadata for the main worktree.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub main: Option<WorktreeMeta>,
    /// Metadata for linked worktrees keyed by admin-dir name.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub worktrees: BTreeMap<String, WorktreeMeta>,
}

impl Default for MetaFile {
    fn default() -> Self {
        Self {
            version: 1,
            main: None,
            worktrees: BTreeMap::new(),
        }
    }
}

impl MetaFile {
    /// Stored metadata for `key`, if any.
    pub fn get(&self, key: &WorktreeKey) -> Option<&WorktreeMeta> {
        match key {
            WorktreeKey::Main => self.main.as_ref(),
            WorktreeKey::Linked(name) => self.worktrees.get(name),
        }
    }

    /// Clone of the stored metadata or `WorktreeMeta::default()`.
    pub fn get_or_default(&self, key: &WorktreeKey) -> WorktreeMeta {
        self.get(key).cloned().unwrap_or_default()
    }

    /// Mutable entry, inserting a default (with `created_at = now`) if absent.
    pub fn entry(&mut self, key: &WorktreeKey, now: i64) -> &mut WorktreeMeta {
        let fresh = || WorktreeMeta {
            created_at: Some(now),
            ..WorktreeMeta::default()
        };
        match key {
            WorktreeKey::Main => self.main.get_or_insert_with(fresh),
            WorktreeKey::Linked(name) => self.worktrees.entry(name.clone()).or_insert_with(fresh),
        }
    }

    /// Insert or replace; sets `updated_at = now` and `created_at` (if None)
    /// to `now`.
    ///
    /// If `meta.created_at` is `None` but an entry already exists, the
    /// existing creation time is kept rather than reset to `now`.
    pub fn upsert(&mut self, key: &WorktreeKey, mut meta: WorktreeMeta, now: i64) {
        let previous_created = self.get(key).and_then(|m| m.created_at);
        meta.created_at = meta.created_at.or(previous_created).or(Some(now));
        meta.updated_at = Some(now);
        match key {
            WorktreeKey::Main => self.main = Some(meta),
            WorktreeKey::Linked(name) => {
                self.worktrees.insert(name.clone(), meta);
            }
        }
    }

    /// Remove and return the metadata stored for `key`.
    pub fn remove(&mut self, key: &WorktreeKey) -> Option<WorktreeMeta> {
        match key {
            WorktreeKey::Main => self.main.take(),
            WorktreeKey::Linked(name) => self.worktrees.remove(name),
        }
    }

    /// Drop linked entries whose key is not in `live`; returns how many
    /// were removed. The `main` entry is never dropped.
    pub fn retain_live(&mut self, live: &[WorktreeKey]) -> usize {
        let live_names: HashSet<&str> = live
            .iter()
            .filter_map(|k| match k {
                WorktreeKey::Linked(name) => Some(name.as_str()),
                WorktreeKey::Main => None,
            })
            .collect();
        let before = self.worktrees.len();
        self.worktrees
            .retain(|name, _| live_names.contains(name.as_str()));
        before - self.worktrees.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linked(name: &str) -> WorktreeKey {
        WorktreeKey::Linked(name.to_owned())
    }

    #[test]
    fn work_state_parses_exact_names_case_insensitively() {
        for st in WorkState::ALL {
            assert_eq!(st.as_str().parse::<WorkState>(), Ok(st));
            assert_eq!(st.as_str().to_uppercase().parse::<WorkState>(), Ok(st));
        }
        assert_eq!("  Done ".parse::<WorkState>(), Ok(WorkState::Done));
    }

    #[test]
    fn work_state_parses_unique_prefixes() {
        assert_eq!("rev".parse::<WorkState>(), Ok(WorkState::Review));
        assert_eq!("a".parse::<WorkState>(), Ok(WorkState::Active));
        assert_eq!("BL".parse::<WorkState>(), Ok(WorkState::Blocked));
        assert_eq!("pl".parse::<WorkState>(), Ok(WorkState::Planned));
        assert_eq!("pa".parse::<WorkState>(), Ok(WorkState::Paused));
        assert_eq!("d".parse::<WorkState>(), Ok(WorkState::Done));
    }

    #[test]
    fn work_state_rejects_ambiguous_prefix() {
        let err = "p".parse::<WorkState>().unwrap_err();
        assert!(err.contains("ambiguous"), "{err}");
        assert!(err.contains("planned") && err.contains("paused"), "{err}");
    }

    #[test]
    fn work_state_error_lists_valid_states() {
        for bad in ["nope", "", "   ", "actives"] {
            let err = bad.parse::<WorkState>().unwrap_err();
            for st in WorkState::ALL {
                assert!(err.contains(st.as_str()), "{err}");
            }
        }
    }

    #[test]
    fn work_state_display_and_cycle() {
        assert_eq!(WorkState::Review.to_string(), "review");
        assert_eq!(WorkState::Done.next(), WorkState::Active);
        assert_eq!(WorkState::Active.prev(), WorkState::Done);
        assert!(WorkState::Active < WorkState::Done);
    }

    #[test]
    fn parse_tags_splits_trims_and_dedups() {
        assert_eq!(parse_tags("a, b  c,,#d, a ,#b"), vec!["a", "b", "c", "d"]);
        assert_eq!(parse_tags("  "), Vec::<String>::new());
        assert_eq!(parse_tags("#"), Vec::<String>::new());
        assert_eq!(parse_tags("x\ty\nz"), vec!["x", "y", "z"]);
        assert_eq!(parse_tags("Rust,rust"), vec!["Rust", "rust"]);
    }

    #[test]
    fn get_and_entry_for_main_and_linked() {
        let mut file = MetaFile::default();
        assert!(file.get(&WorktreeKey::Main).is_none());
        file.entry(&WorktreeKey::Main, 10).purpose = "main work".into();
        file.entry(&linked("feat"), 20).pinned = true;
        let main = file.get(&WorktreeKey::Main).unwrap();
        assert_eq!(main.purpose, "main work");
        assert_eq!(main.created_at, Some(10));
        let feat = file.get(&linked("feat")).unwrap();
        assert!(feat.pinned);
        assert_eq!(feat.created_at, Some(20));
        // Existing entries are not re-stamped.
        assert_eq!(file.entry(&linked("feat"), 99).created_at, Some(20));
        assert_eq!(
            file.get_or_default(&linked("missing")),
            WorktreeMeta::default()
        );
    }

    #[test]
    fn upsert_sets_timestamps() {
        let mut file = MetaFile::default();
        let key = linked("x");
        file.upsert(
            &key,
            WorktreeMeta {
                purpose: "p".into(),
                ..Default::default()
            },
            100,
        );
        let m = file.get(&key).unwrap();
        assert_eq!((m.created_at, m.updated_at), (Some(100), Some(100)));

        // Fresh meta without created_at keeps the stored creation time.
        file.upsert(&key, WorktreeMeta::default(), 200);
        let m = file.get(&key).unwrap();
        assert_eq!((m.created_at, m.updated_at), (Some(100), Some(200)));

        // Explicit created_at is respected.
        file.upsert(
            &key,
            WorktreeMeta {
                created_at: Some(5),
                ..Default::default()
            },
            300,
        );
        let m = file.get(&key).unwrap();
        assert_eq!((m.created_at, m.updated_at), (Some(5), Some(300)));

        file.upsert(&WorktreeKey::Main, WorktreeMeta::default(), 7);
        assert_eq!(file.get(&WorktreeKey::Main).unwrap().created_at, Some(7));
    }

    #[test]
    fn remove_entries() {
        let mut file = MetaFile::default();
        file.entry(&WorktreeKey::Main, 1);
        file.entry(&linked("a"), 1);
        assert!(file.remove(&linked("a")).is_some());
        assert!(file.remove(&linked("a")).is_none());
        assert!(file.remove(&WorktreeKey::Main).is_some());
        assert!(file.main.is_none());
    }

    #[test]
    fn retain_live_drops_only_dead_linked_entries() {
        let mut file = MetaFile::default();
        file.entry(&WorktreeKey::Main, 1);
        for n in ["a", "b", "c"] {
            file.entry(&linked(n), 1);
        }
        let removed = file.retain_live(&[linked("b"), WorktreeKey::Main]);
        assert_eq!(removed, 2);
        assert!(file.main.is_some());
        assert_eq!(file.worktrees.keys().collect::<Vec<_>>(), vec!["b"]);
        assert_eq!(file.retain_live(&[]), 1);
        assert!(file.main.is_some());
    }

    #[test]
    fn toml_round_trip_full() {
        let mut file = MetaFile {
            main: Some(WorktreeMeta {
                purpose: "trunk".into(),
                ..Default::default()
            }),
            ..MetaFile::default()
        };
        file.worktrees.insert(
            "feat-x".into(),
            WorktreeMeta {
                purpose: "Feature X".into(),
                state: WorkState::Review,
                tags: vec!["ui".into(), "urgent".into()],
                notes: "line 1\nline 2".into(),
                link: Some("https://example.com/pr/1".into()),
                pinned: true,
                created_at: Some(1),
                updated_at: Some(2),
                merged: Some(MergeRecord {
                    into: "main".into(),
                    branch: "feat".into(),
                    head: "abc".into(),
                    at: 3,
                }),
            },
        );
        let text = toml::to_string_pretty(&file).unwrap();
        let back: MetaFile = toml::from_str(&text).unwrap();
        assert_eq!(back, file);
    }

    #[test]
    fn empty_fields_are_not_serialized() {
        let mut file = MetaFile::default();
        file.worktrees.insert("w".into(), WorktreeMeta::default());
        let text = toml::to_string(&file).unwrap();
        for absent in [
            "purpose",
            "tags",
            "notes",
            "link",
            "pinned",
            "created_at",
            "main",
        ] {
            assert!(!text.contains(absent), "{absent} in {text}");
        }
        assert!(text.contains("state = \"active\""), "{text}");
    }

    #[test]
    fn partial_and_legacy_files_deserialize() {
        let back: MetaFile = toml::from_str("").unwrap();
        assert_eq!(back, MetaFile::default());

        let back: MetaFile = toml::from_str("[worktrees.a]\npurpose = \"x\"\n").unwrap();
        assert_eq!(back.version, 1);
        let a = &back.worktrees["a"];
        assert_eq!(a.purpose, "x");
        assert_eq!(a.state, WorkState::Active);
        assert!(a.tags.is_empty() && !a.pinned && a.created_at.is_none());
    }

    #[test]
    fn unknown_future_fields_are_tolerated() {
        let text = r#"
version = 2
future_root = true

[main]
state = "done"
colour = "red"

[worktrees.a]
purpose = "x"
priority = 3
[worktrees.a.extra]
nested = 1
"#;
        let back: MetaFile = toml::from_str(text).unwrap();
        assert_eq!(back.version, 2);
        assert_eq!(back.main.unwrap().state, WorkState::Done);
        assert_eq!(back.worktrees["a"].purpose, "x");
    }
}

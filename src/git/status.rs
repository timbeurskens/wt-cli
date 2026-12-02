//! Parsing of `git status --porcelain=v2 --branch -z` and `git log`.

/// Aggregated working-tree status of one worktree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatusSummary {
    /// Entries with a change in the index (X != '.').
    pub staged: u32,
    /// Entries with a change in the worktree (Y != '.').
    pub modified: u32,
    pub untracked: u32,
    /// Unmerged (`u`) entries.
    pub conflicted: u32,
    /// `# branch.upstream`, if set.
    pub upstream: Option<String>,
    /// Commits ahead of upstream (`None` when there is no upstream / no ab line).
    pub ahead: Option<u32>,
    pub behind: Option<u32>,
    /// Every changed path in output order.
    pub files: Vec<FileChange>,
}

impl StatusSummary {
    /// True when there are no staged, modified, untracked or conflicted files.
    pub fn is_clean(&self) -> bool {
        self.staged == 0 && self.modified == 0 && self.untracked == 0 && self.conflicted == 0
    }

    /// Staged, modified or conflicted files (untracked ones aside): what a
    /// merge into this worktree would refuse.
    pub fn has_tracked_changes(&self) -> bool {
        self.staged + self.modified + self.conflicted > 0
    }

    /// Total number of changed entries.
    pub fn change_count(&self) -> usize {
        self.files.len()
    }
}

/// One changed path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    /// Path relative to the worktree root (for renames: the new path).
    pub path: String,
    /// For renames/copies, the original path.
    pub orig_path: Option<String>,
    /// Index status letter (porcelain X): 'M','A','D','R','C','T','U','.',
    /// or '?' for untracked.
    pub index: char,
    /// Worktree status letter (porcelain Y), '?' for untracked.
    pub worktree: char,
}

impl FileChange {
    pub fn is_untracked(&self) -> bool {
        self.index == '?'
    }
    pub fn is_conflicted(&self) -> bool {
        self.index == 'U' || self.worktree == 'U'
    }
}

/// Parse `git status --porcelain=v2 --branch -z` output.
///
/// Entry kinds (NUL-separated): `# branch.oid|head|upstream|ab ...` headers,
/// `1 XY ... <path>` ordinary, `2 XY ... <path>` followed by an *extra*
/// NUL-separated field holding the original path, `u XY ... <path>` unmerged
/// (counts as conflicted; record with index='U', worktree='U' regardless of
/// XY), `? <path>` untracked, `! <path>` ignored (skipped).
/// Paths may contain spaces: the path is everything after the fixed number
/// of space-separated fields (8 for `1`, 9 for `2`, 10 for `u`).
/// `# branch.ab +A -B` sets ahead=A, behind=B.
pub fn parse_status_v2(porcelain_z: &str) -> StatusSummary {
    let mut summary = StatusSummary::default();
    let mut fields = porcelain_z.split('\0');
    while let Some(field) = fields.next() {
        let Some((kind, rest)) = field.split_once(' ') else {
            continue;
        };
        match kind {
            "#" => apply_header(&mut summary, rest),
            "1" => summary.push_tracked(rest, ORDINARY_FIELDS, None),
            "2" => {
                // The original path is the next NUL-separated field.
                let orig = fields.next().map(str::to_owned);
                summary.push_tracked(rest, RENAME_FIELDS, orig);
            }
            "u" => summary.push_unmerged(rest),
            "?" => summary.push_untracked(rest),
            _ => {} // "!" (ignored) and anything unknown
        }
    }
    summary
}

/// Fields (excluding the leading kind) before the path in a `1` entry:
/// `XY sub mH mI mW hH hI`.
const ORDINARY_FIELDS: usize = 7;
/// Fields before the path in a `2` entry: `XY sub mH mI mW hH hI Xscore`.
const RENAME_FIELDS: usize = 8;
/// Fields before the path in a `u` entry: `XY sub m1 m2 m3 mW h1 h2 h3`.
const UNMERGED_FIELDS: usize = 9;

/// Apply a `# <name> <value>` header (without the leading `# `).
fn apply_header(summary: &mut StatusSummary, header: &str) {
    let (name, value) = header.split_once(' ').unwrap_or((header, ""));
    match name {
        "branch.upstream" if !value.is_empty() => summary.upstream = Some(value.to_owned()),
        "branch.ab" => {
            let mut parts = value.split(' ');
            let ahead = parts
                .next()
                .and_then(|a| a.strip_prefix('+'))
                .and_then(|a| a.parse().ok());
            let behind = parts
                .next()
                .and_then(|b| b.strip_prefix('-'))
                .and_then(|b| b.parse().ok());
            if let (Some(ahead), Some(behind)) = (ahead, behind) {
                summary.ahead = Some(ahead);
                summary.behind = Some(behind);
            }
        }
        _ => {}
    }
}

/// Split an entry body into its `XY` letters and the trailing path, where
/// the path follows `fixed` space-separated fields (the first being `XY`).
fn split_entry(rest: &str, fixed: usize) -> Option<(char, char, &str)> {
    let mut parts = rest.splitn(fixed + 1, ' ');
    let mut xy = parts.next()?.chars();
    let (x, y) = (xy.next()?, xy.next()?);
    if xy.next().is_some() {
        return None;
    }
    let path = parts.nth(fixed - 1)?;
    (!path.is_empty()).then_some((x, y, path))
}

impl StatusSummary {
    fn push_tracked(&mut self, rest: &str, fixed: usize, orig_path: Option<String>) {
        let Some((index, worktree, path)) = split_entry(rest, fixed) else {
            return;
        };
        if index != '.' {
            self.staged += 1;
        }
        if worktree != '.' {
            self.modified += 1;
        }
        self.files.push(FileChange {
            path: path.to_owned(),
            orig_path,
            index,
            worktree,
        });
    }

    fn push_unmerged(&mut self, rest: &str) {
        let Some((_, _, path)) = split_entry(rest, UNMERGED_FIELDS) else {
            return;
        };
        self.conflicted += 1;
        self.files.push(FileChange {
            path: path.to_owned(),
            orig_path: None,
            index: 'U',
            worktree: 'U',
        });
    }

    fn push_untracked(&mut self, path: &str) {
        if path.is_empty() {
            return;
        }
        self.untracked += 1;
        self.files.push(FileChange {
            path: path.to_owned(),
            orig_path: None,
            index: '?',
            worktree: '?',
        });
    }
}

/// One commit from `git log`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitInfo {
    /// Abbreviated sha.
    pub sha: String,
    pub subject: String,
    pub author: String,
    /// Committer date, unix seconds.
    pub timestamp: i64,
}

/// `--format` string whose output [`parse_log`] understands:
/// fields separated by 0x1f, records terminated by 0x1e.
pub const LOG_FORMAT: &str = "%h%x1f%s%x1f%an%x1f%ct%x1e";

/// Parse `git log --format=LOG_FORMAT` output. Malformed records are skipped;
/// surrounding whitespace/newlines between records are tolerated.
pub fn parse_log(out: &str) -> Vec<CommitInfo> {
    out.split('\x1e').filter_map(parse_commit).collect()
}

/// Parse one `sha 0x1f subject 0x1f author 0x1f timestamp` record.
fn parse_commit(record: &str) -> Option<CommitInfo> {
    // Only strip line breaks: the subject itself is never touched.
    let record = record.trim_matches(|c| c == '\n' || c == '\r');
    let mut fields = record.split('\x1f');
    let sha = fields.next()?.trim();
    let subject = fields.next()?;
    let author = fields.next()?;
    let timestamp = fields.next()?.trim().parse().ok()?;
    if sha.is_empty() || fields.next().is_some() {
        return None;
    }
    Some(CommitInfo {
        sha: sha.to_owned(),
        subject: subject.to_owned(),
        author: author.to_owned(),
        timestamp,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: &str = "1234567890abcdef1234567890abcdef12345678";

    fn ordinary(xy: &str, path: &str) -> String {
        format!("1 {xy} N... 100644 100644 100644 {H} {H} {path}")
    }

    #[test]
    fn empty_output_is_clean() {
        let s = parse_status_v2("");
        assert!(s.is_clean());
        assert_eq!(s, StatusSummary::default());
        assert_eq!(s.change_count(), 0);
    }

    #[test]
    fn branch_headers() {
        let input = format!(
            "# branch.oid {H}\0# branch.head main\0# branch.upstream origin/main\0# branch.ab +3 -12\0"
        );
        let s = parse_status_v2(&input);
        assert_eq!(s.upstream.as_deref(), Some("origin/main"));
        assert_eq!(s.ahead, Some(3));
        assert_eq!(s.behind, Some(12));
        assert!(s.is_clean());
    }

    #[test]
    fn no_upstream_means_no_ab() {
        let s = parse_status_v2("# branch.oid (initial)\0# branch.head (detached)\0");
        assert_eq!(s.upstream, None);
        assert_eq!(s.ahead, None);
        assert_eq!(s.behind, None);
    }

    #[test]
    fn malformed_ab_is_ignored() {
        let s = parse_status_v2("# branch.ab +x -1\0# branch.ab\0");
        assert_eq!((s.ahead, s.behind), (None, None));
    }

    #[test]
    fn ordinary_entries_count_staged_and_modified() {
        let input = format!(
            "{}\0{}\0{}\0{}\0",
            ordinary("M.", "staged.rs"),
            ordinary(".M", "dirty.rs"),
            ordinary("MM", "both.rs"),
            ordinary("A.", "dir/new file.rs"),
        );
        let s = parse_status_v2(&input);
        assert_eq!(s.staged, 3);
        assert_eq!(s.modified, 2);
        assert_eq!(s.untracked, 0);
        assert_eq!(s.conflicted, 0);
        assert_eq!(s.change_count(), 4);
        assert_eq!(
            s.files[3],
            FileChange {
                path: "dir/new file.rs".into(),
                orig_path: None,
                index: 'A',
                worktree: '.'
            }
        );
        assert!(!s.is_clean());
    }

    #[test]
    fn path_with_multiple_spaces_is_preserved() {
        let input = format!("{}\0", ordinary(".M", "a  b   c.txt"));
        assert_eq!(parse_status_v2(&input).files[0].path, "a  b   c.txt");
    }

    #[test]
    fn rename_consumes_extra_original_path_field() {
        let input = format!(
            "2 R. N... 100644 100644 100644 {H} {H} R100 new name.rs\0old name.rs\0{}\0",
            ordinary(".M", "after.rs")
        );
        let s = parse_status_v2(&input);
        assert_eq!(s.files.len(), 2);
        assert_eq!(
            s.files[0],
            FileChange {
                path: "new name.rs".into(),
                orig_path: Some("old name.rs".into()),
                index: 'R',
                worktree: '.',
            }
        );
        assert_eq!(s.files[1].path, "after.rs");
        assert_eq!(s.staged, 1);
        assert_eq!(s.modified, 1);
    }

    #[test]
    fn copy_with_worktree_change() {
        let input = format!("2 CM N... 100644 100644 100644 {H} {H} C75 copy.rs\0src.rs\0");
        let s = parse_status_v2(&input);
        assert_eq!(s.files[0].index, 'C');
        assert_eq!(s.files[0].orig_path.as_deref(), Some("src.rs"));
        assert_eq!((s.staged, s.modified), (1, 1));
    }

    #[test]
    fn unmerged_entries_are_conflicts_only() {
        let input = format!("u AA N... 100644 100644 100644 100644 {H} {H} {H} both added.txt\0");
        let s = parse_status_v2(&input);
        assert_eq!(s.conflicted, 1);
        assert_eq!((s.staged, s.modified, s.untracked), (0, 0, 0));
        let f = &s.files[0];
        assert_eq!(f.path, "both added.txt");
        assert_eq!((f.index, f.worktree), ('U', 'U'));
        assert!(f.is_conflicted());
        assert!(!s.is_clean());
    }

    #[test]
    fn untracked_and_ignored() {
        let s = parse_status_v2("? new file.txt\0? dir/\0! target/\0! ignored.log\0");
        assert_eq!(s.untracked, 2);
        assert_eq!(s.files.len(), 2);
        assert!(s.files.iter().all(FileChange::is_untracked));
        assert_eq!(s.files[0].path, "new file.txt");
        assert_eq!(s.files[1].path, "dir/");
        assert_eq!((s.files[0].index, s.files[0].worktree), ('?', '?'));
    }

    #[test]
    fn malformed_entries_are_skipped() {
        let input = format!("1 M.\0garbage\0?\0? \0x y z\0{}", ordinary(".D", "gone.rs"));
        let s = parse_status_v2(&input);
        assert_eq!(s.files.len(), 1);
        assert_eq!(s.files[0].path, "gone.rs");
        assert_eq!(s.modified, 1);
    }

    #[test]
    fn mixed_full_output_in_order() {
        let input = format!(
            "# branch.oid {H}\0# branch.head feat\0# branch.upstream origin/feat\0# branch.ab +0 -0\0\
             {}\02 R. N... 100644 100644 100644 {H} {H} R100 b\0a\0\
             u UU N... 100644 100644 100644 100644 {H} {H} {H} c\0? d\0! e\0",
            ordinary("M.", "m")
        );
        let s = parse_status_v2(&input);
        let paths: Vec<_> = s.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["m", "b", "c", "d"]);
        assert_eq!(
            (s.staged, s.modified, s.untracked, s.conflicted),
            (2, 0, 1, 1)
        );
        assert_eq!((s.ahead, s.behind), (Some(0), Some(0)));
    }

    #[test]
    fn parse_log_records() {
        let out = "abc1234\x1ffix: thing\x1fAlice\x1f1700000000\x1e\n\
                   def5678\x1f  leading spaces kept\x1fBob Smith\x1f1600000000\x1e\n";
        let commits = parse_log(out);
        assert_eq!(
            commits,
            vec![
                CommitInfo {
                    sha: "abc1234".into(),
                    subject: "fix: thing".into(),
                    author: "Alice".into(),
                    timestamp: 1_700_000_000,
                },
                CommitInfo {
                    sha: "def5678".into(),
                    subject: "  leading spaces kept".into(),
                    author: "Bob Smith".into(),
                    timestamp: 1_600_000_000,
                },
            ]
        );
    }

    #[test]
    fn parse_log_skips_malformed_and_tolerates_empty() {
        assert_eq!(parse_log(""), Vec::<CommitInfo>::new());
        assert_eq!(parse_log("\n\n"), Vec::<CommitInfo>::new());
        let out = "a\x1fs\x1fau\x1fnot-a-number\x1e\
                   b\x1fonly two\x1e\
                   \x1fs\x1fau\x1f1\x1e\
                   c\x1fs\x1fau\x1f1\x1fextra\x1e\
                   d\x1fempty subject ok\x1f\x1f-5\x1e";
        let commits = parse_log(out);
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].sha, "d");
        assert_eq!(commits[0].author, "");
        assert_eq!(commits[0].timestamp, -5);
    }

    #[test]
    fn parse_log_without_trailing_separator() {
        let commits = parse_log("a\x1fs\x1fau\x1f42");
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].timestamp, 42);
    }
}

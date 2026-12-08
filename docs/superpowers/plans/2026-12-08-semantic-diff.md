# Semantic Review (entity-level diffs via sem-core) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Show which functions, types and sections a worktree changed — not just which lines — in the review view (`R`) and from `wt diff`, with formatting-only edits called out and one key to jump to each changed entity's hunk.

**Architecture:** A new back-end module `src/semantic.rs` collects before/after file contents with the git CLI (merge base → working tree, plus untracked files) and hands them to `sem_core::parser::differ::compute_semantic_diff`. It converts sem's `SemanticChange`s into wt's own small, serialisable model (`SemanticSummary`), so no sem-core type leaks into `app/` or `ui/`. `review::load` fills a new `ReviewDiff::semantic` field and a list of patch anchors; the review view renders an entity section above the patch; `wt diff` prints the same summary as text or JSON.

**Tech Stack:** Rust 2024 (MSRV 1.100), ratatui, clap, rayon; `sem-core` 0.30.1 (tree-sitter); git CLI via `crate::git::Git`.

**Spec:** None — the user chose to skip the design round ("dive in, use sem-core"). The decisions are recorded in Approaches and Global Constraints below.

## Approaches (decided)

- **sem-core as a library (chosen by the user)** over shelling out to the `sem` binary: no runtime dependency to install, no GNU Parallel `sem` name clash, typed results.
- **wt collects file contents with the git CLI**, not sem-core's `git` feature: that feature pulls in `git2`/libgit2, and wt deliberately drives the `git` executable (`GIT_OPTIONAL_LOCKS=0`, exact `git worktree` semantics). `FileChange` and `compute_semantic_diff` work without it (verified in a spike).
- **Grammar set: `grammar-core`** (Rust, TypeScript, JavaScript, Python, Go, Java) plus sem's built-in non-grammar plugins (Markdown headings, TOML sections, chunk fallback). `grammar-all` adds ~25 more C-compiled grammars; it is a one-line change later if wanted. Spike: release build of sem-core with this set ≈ 28 s cold, binary ≈ 9 MB unstripped (wt today: 3.2 MB stripped).

## Global Constraints

- `cargo build`, `cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --all` pass at the end of every task.
- Dependency line, exactly: `sem-core = { version = "0.30.1", default-features = false, features = ["grammar-core", "parallel"] }`. No other new crates. No `git2`.
- MSRV is 1.100 (raised from 1.85 at the user's request): `cargo +1.100.0 check --all-targets` passes.
- Only `src/semantic.rs` imports `sem_core`. `App` stays pure; no git or file I/O in `src/app/*` or `src/ui/*`.
- No `#[allow]`, no `unwrap()`/`expect()` outside tests. Semantic analysis never fails the review: errors become a note in the summary, the line diff still shows.
- Caps: `MAX_FILES = 200` files analysed per summary; `MAX_FILE_BYTES = 512 * 1024` per side. Over the cap → listed in `skipped`, not analysed.
- Glyphs (shared by TUI and CLI): added `+`, modified `~`, deleted `−` (U+2212, as elsewhere in wt), moved/renamed `→`, reordered `↕`. Line ranges render as `L{start}–{end}` (en dash); one-line ranges as `L{start}`.
- Styles from `ui/theme.rs` only: added `clean()`, modified `modified()`, deleted `error()`, moved/renamed/reordered `branch()`, format-only rows and notes `dim()`, file names `bold()`.

## Review Focus

1. **Lockfiles and generated text** (`Cargo.lock`, `package-lock.json`, `.txt`): sem emits one `chunk` entity per 20-line region. These must collapse to one `~N regions` row per file, never a wall of `lines 21-40` rows (Task 1 test).
2. **Binary or non-UTF-8 files Claude adds** (images, untracked or tracked): skipped with `"<path> (binary)"`, never passed to sem, never a panic (Task 2 test).
3. **Renamed files** (`git mv`, detected by `--find-renames`): before-content is read from the *old* path so entities show as moved, not deleted + added (Task 2 test).
4. **Huge reviews** (hundreds of changed files): only the first `MAX_FILES` are analysed, the rest summarised as one `"N more files not analysed"` note; the patch still loads (Task 2 test).
5. **No usable base** (repo without commits, `from == None`): empty summary, no error, review still opens (Task 2 test).

---

### Task 1: sem-core dependency and the `semantic` model

**Files:**
- Modify: `Cargo.toml` (`[dependencies]`), `Cargo.lock`
- Create: `src/semantic.rs`
- Modify: `src/lib.rs` (`pub mod semantic;`, add `semantic.rs` to the layering list under feature back-ends), `README.md` Design list and AGENTS.md layer list (add `semantic.rs` next to `review.rs`)

**Interfaces:**
- Produces (all `#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]`, plus `Default` where noted):
  - `pub enum ChangeKind { Added, Modified, Deleted, Moved, Renamed, Reordered }` — `#[serde(rename_all = "lowercase")]`
  - `pub struct EntityDiff { pub file: String, pub kind: String, pub name: String, pub change: ChangeKind, pub from: Option<String>, pub cosmetic: bool, pub lines: Option<(usize, usize)>, pub old_lines: Option<(usize, usize)> }`
    - `from`: old entity name for `Renamed`, old file path for `Moved`, else `None`.
    - `cosmetic`: `structural_change == Some(false)` (formatting/comments only).
    - `lines`: new-side 1-based range; `None` for `Deleted` (sem reports old lines in `start_line` for deletions — do not copy them). `old_lines`: from `old_start_line`/`old_end_line` when both are `Some`.
    - `kind`: sem's `entity_type`, except `"orphan"` becomes `"top-level"`.
  - `pub struct Regions { pub file: String, pub count: usize }` — collapsed `chunk` entities.
  - `#[derive(Default)] pub struct SemanticSummary { pub entities: Vec<EntityDiff>, pub regions: Vec<Regions>, pub skipped: Vec<String> }`
  - `pub struct Counts { pub added: usize, pub modified: usize, pub deleted: usize, pub moved: usize, pub cosmetic: usize }` (`moved` counts Moved + Renamed + Reordered)
  - `impl SemanticSummary { pub fn is_empty(&self) -> bool; pub fn counts(&self) -> Counts }` — `is_empty` is true when `entities` and `regions` are both empty (skipped notes alone do not count).
  - `impl EntityDiff { pub fn glyph(&self) -> &'static str; pub fn lines_label(&self) -> Option<String> }` — `lines_label` uses `lines`, else `old_lines`.
  - `pub fn summarize(changes: &[sem_core::git::types::FileChange]) -> SemanticSummary` — crate-internal input type is fine here; only this module names it.

- [ ] **Step 1: Add the dependency** with the exact line from Global Constraints; run `cargo build`. Expected: builds.

- [ ] **Step 2: Write the failing tests** in `src/semantic.rs` `mod tests` (inputs and outputs below were verified against sem-core 0.30.1):

```rust
fn change(path: &str, old: Option<&str>, before: Option<&str>, after: Option<&str>) -> FileChange { /* status from which sides are Some; Renamed when old.is_some() */ }

#[test]
fn rust_functions_are_reported_with_format_only_edits_marked() {
    let s = summarize(&[change("src/a.rs", None,
        Some("fn keep() -> u32 {\n    1\n}\n\nfn tidy() -> u32 {\n    2\n}\n\nfn gone() -> u32 {\n    3\n}\n"),
        Some("fn keep() -> u32 {\n    10\n}\n\nfn tidy() -> u32 {\n        2\n}\n\nfn fresh() -> bool {\n    true\n}\n"))]);
    let rows: Vec<_> = s.entities.iter().map(|e| (e.name.as_str(), &e.change, e.cosmetic, e.lines)).collect();
    assert_eq!(rows, [
        ("keep", &ChangeKind::Modified, false, Some((1, 3))),
        ("tidy", &ChangeKind::Modified, true, Some((5, 7))),
        ("fresh", &ChangeKind::Added, false, Some((9, 11))),
        ("gone", &ChangeKind::Deleted, false, None),
    ]);
    assert_eq!(s.entities[3].old_lines, Some((9, 11)));
    assert_eq!(s.counts(), Counts { added: 1, modified: 2, deleted: 1, moved: 0, cosmetic: 1 });
}

#[test]
fn renamed_file_reports_moved_entities_with_their_origin() {
    let body = "fn same() -> i32 {\n    7\n}\n";
    let s = summarize(&[change("src/to.rs", Some("src/from.rs"), Some(body), Some(body))]);
    assert_eq!(s.entities[0].change, ChangeKind::Moved);
    assert_eq!(s.entities[0].from.as_deref(), Some("src/from.rs"));
    assert_eq!(s.entities[0].glyph(), "→");
}

#[test]
fn chunks_collapse_into_regions_per_file() {
    let before: String = (0..60).map(|i| format!("[[package]]\nname = \"p{i}\"\nversion = \"1.0.0\"\n\n")).collect();
    let after = before.replace("p3\"\nversion = \"1.0.0", "p3\"\nversion = \"1.0.1")
        .replace("p50\"\nversion = \"1.0.0", "p50\"\nversion = \"2.0.0");
    let s = summarize(&[
        change("Cargo.lock", None, Some(&before), Some(&after)),
        change("notes.txt", None, Some("hello\n"), Some("world\n")),
    ]);
    assert!(s.entities.is_empty());
    assert_eq!(s.regions, [Regions { file: "Cargo.lock".into(), count: 2 }, Regions { file: "notes.txt".into(), count: 1 }]);
    assert!(!s.is_empty());
}

#[test]
fn labels() { /* lines_label: Some((1,3)) → "L1–3", Some((4,4)) → "L4", deleted uses old_lines; glyph per ChangeKind as in Global Constraints */ }
```

- [ ] **Step 3: Run** `cargo test semantic::` — Expected: FAIL (items not defined).

- [ ] **Step 4: Implement `summarize`.** Keep one `static REGISTRY: LazyLock<ParserRegistry>` built with `sem_core::parser::plugins::create_default_registry()` (plugins are `Send + Sync`). Call `compute_semantic_diff(changes, &REGISTRY, None, None)`. Map each change; `entity_type == "chunk"` increments the file's `Regions` instead of producing an entity. Order: entities stably sorted by `(file, lines.or(old_lines).0)`; regions in first-seen order. Add `//!` and `///` docs for the module and public items.

- [ ] **Step 5: Run** `cargo test semantic::` — Expected: PASS. Then `cargo +1.100.0 check --all-targets` — Expected: success.

- [ ] **Step 6: Commit** — `git add Cargo.toml Cargo.lock src/semantic.rs src/lib.rs README.md AGENTS.md && git commit -m "feat: entity-level change summary via sem-core"`

---

### Task 2: Collect contents from git and attach the summary to `ReviewDiff`

**Files:**
- Modify: `src/semantic.rs` (add `load`, constants, tests)
- Modify: `src/review.rs:17-33` (`ReviewDiff::semantic`), `src/review.rs:45-96` (`load`), its test at `:451`

**Interfaces:**
- Consumes: `summarize`, `SemanticSummary` (Task 1).
- Produces:
  - `pub const MAX_FILES: usize = 200;` `pub const MAX_FILE_BYTES: usize = 512 * 1024;`
  - `pub fn load(git: &Git, from: Option<&str>, untracked: &[String]) -> crate::Result<SemanticSummary>` — `git` is positioned at the worktree root (`repo.git.at(path)`); `from` is the merge base / `HEAD` exactly as `review::load` computes it; `None` → `Ok(SemanticSummary::default())`.
  - `ReviewDiff { …, pub semantic: SemanticSummary }` (still `Default`, `PartialEq`, `Eq`).

- [ ] **Step 1: Write the failing tests** in `src/semantic.rs`, building a throwaway repo with `crate::testutil::git` and `tempfile` like `review::tests::diff_covers_commits_uncommitted_and_untracked_work`:

```rust
#[test]
fn load_covers_committed_uncommitted_renamed_untracked_and_binary_files() {
    // main: src/lib.rs = keep() + gone(); src/from.rs = same()
    // feat (committed): keep() body changed; `git mv src/from.rs src/to.rs`
    // uncommitted: gone() deleted from src/lib.rs
    // untracked: src/new.rs = "pub struct Token {\n    pub value: String,\n}\n"; logo.png = [0x89, b'P', b'N', b'G', 0, 1]
    let mb = git(&root, &["merge-base", "main", "HEAD"]);
    let s = load(&Git::new(&root), Some(mb.trim()), &["logo.png".into(), "src/new.rs".into()]).unwrap();
    let rows: Vec<_> = s.entities.iter().map(|e| (e.file.as_str(), e.name.as_str(), e.change.clone())).collect();
    assert_eq!(rows, [
        ("src/lib.rs", "keep", ChangeKind::Modified),
        ("src/lib.rs", "gone", ChangeKind::Deleted),
        ("src/new.rs", "Token", ChangeKind::Added),
        ("src/to.rs", "same", ChangeKind::Moved),
    ]);
    assert_eq!(s.skipped, ["logo.png (binary)"]);
}

#[test]
fn without_a_base_the_summary_is_empty() {
    assert_eq!(load(&Git::new(&root), None, &[]).unwrap(), SemanticSummary::default());
}

#[test]
fn files_over_the_cap_are_noted_not_analysed() {
    // 205 untracked files f000.py … f204.py, each "def f():\n    pass\n"
    let s = load(&Git::new(&root), Some("HEAD"), &untracked).unwrap();
    assert_eq!(s.entities.len(), MAX_FILES);
    assert_eq!(s.skipped, ["5 more files not analysed"]);
}
```

In `review.rs`, extend `diff_covers_commits_uncommitted_and_untracked_work`: `assert!(d.semantic.regions.iter().any(|r| r.file == "a.txt"))`.

- [ ] **Step 2: Run** `cargo test semantic:: review::` — Expected: FAIL.

- [ ] **Step 3: Implement `semantic::load`.**
  - Changed tracked files: `git diff --name-status -z --find-renames --no-ext-diff --no-textconv <from> --`. Records are `X\0path\0`, or `Rnnn\0old\0new\0` / `Cnnn\0old\0new\0` (copy → Added at `new`). `T` → Modified.
  - Untracked paths → Added, appended after tracked files.
  - Take the first `MAX_FILES` entries; if more, push `"{n} more files not analysed"` to `skipped` **last**.
  - Before side: `git show <from>:<old or path>` (`Git::run` is lossy UTF-8). After side: `std::fs::read(git.dir().join(path))`; anything that is not a regular file is skipped as `"<path> (not a file)"`.
  - Binary: a side containing a NUL byte, an after side that is not valid UTF-8, or a before side containing `U+FFFD` → `"<path> (binary)"`. Over `MAX_FILE_BYTES` on either side → `"<path> (too large)"`.
  - Read contents with `rayon` `par_iter` (already a dependency); keep the git order.

- [ ] **Step 4: Wire into `review::load`.** After the existing `rayon::join`, set `diff.semantic = semantic::load(&git, from.as_deref(), &diff.untracked).unwrap_or_else(|e| SemanticSummary { skipped: vec![format!("semantic diff unavailable: {e}")], ..Default::default() })`.

- [ ] **Step 5: Run** `cargo test` — Expected: PASS.

- [ ] **Step 6: Commit** — `git commit -am "feat: semantic summary for review diffs"` (add `src/semantic.rs` explicitly if needed).

---

### Task 3: Entity section in the review view

**Files:**
- Modify: `src/ui/review.rs:139-195` (`diff_header` gains the entity section)
- Modify: `src/app/review.rs:39-57` (replace `ReviewView::max_scroll` with `App::review_max_scroll`; add `App::review_header_len`), its callers in `key_review`
- Modify: `src/ui/mod.rs:918-938` (`test_support::review_diff` fixture gets a semantic summary), tests near `:1293`

**Interfaces:**
- Consumes: `SemanticSummary`, `EntityDiff::{glyph, lines_label}`, `SemanticSummary::counts` (Task 1).
- Produces:
  - `pub fn review_header_len(&self, view: &ReviewView) -> usize` on `App` — exactly the number of lines `ui::review::lines(app, view, width)` returns, for any width (no wrapping happens there, only truncation).
  - `pub fn review_max_scroll(&self, view: &ReviewView) -> usize` on `App` = `review_header_len(view) + patch.len() + 1` for a ready diff, else `0`. `ReviewView::max_scroll` is removed.

Rendering, inserted in `diff_header` after the untracked files and before the blank line, only when `!diff.semantic.is_empty()` or `skipped` is non-empty:

```text
entities  +1 ~2 −1 →1 · 1 format-only          ← label() "entities  ", non-zero counts in their styles, " · N format-only" dim when N > 0
  src/auth.rs                                    ← bold, one row per file that has entities
    ~ function refresh  L1–3                     ← glyph styled by change, kind dim, name plain, " from X" dim when `from`, range dim
    ~ function normalize  L5–7  format only      ← whole row dim when cosmetic
  Cargo.lock  ~4 regions                         ← regions: own row, or appended to the file row when that file also has entities
  1 file not analysed: logo.png (binary)         ← dim, joined with ", ", truncated to width
```

- [ ] **Step 1: Write the failing tests** in `src/ui/mod.rs` tests. Extend `review_diff()` with: `src/auth.rs` `refresh` Modified `lines: Some((1,1))`; `src/auth.rs` `normalize` Modified cosmetic; `src/token_cache.rs` `TokenCache` (`kind: "struct"`) Added; `regions: [Cargo.lock × 4]`; `skipped: ["logo.png (binary)"]`.

```rust
#[test]
fn review_view_lists_changed_entities() {
    // same setup as review_view_shows_run_and_diff, 120×40
    for needle in ["entities", "+1", "~2", "1 format-only", "function refresh", "L1",
                   "format only", "struct TokenCache", "Cargo.lock", "~4 regions",
                   "1 file not analysed: logo.png (binary)"] {
        assert!(s.contains(needle), "{needle}: {s}");
    }
}

#[test]
fn review_header_len_matches_rendered_header() {
    let app = test_support::app_with_claude();
    for mode in test_support::all_modes() {
        if let Mode::Review(view) = &mode {
            for width in [20, 60, 120] {
                assert_eq!(review::lines(&app, view, width).len(), app.review_header_len(view));
            }
        }
    }
}
```

`all_modes()` already contains review modes built from `review_diff()`, so the existing every-mode-at-small-sizes sweeps (`src/ui/mod.rs:1026`, `:1090`) now cover the entity section at narrow widths.

- [ ] **Step 2: Run** `cargo test ui::` — Expected: FAIL.

- [ ] **Step 3: Implement** the section in `diff_header` and the two `App` methods; switch `key_review` to `self.review_max_scroll(&view)`. `lines` in `ui/review.rs` becomes `pub(super)` for the test.

- [ ] **Step 4: Run** `cargo test` — Expected: PASS.

- [ ] **Step 5: Commit** — `git commit -am "feat: show changed entities in the review view"`

---

### Task 4: Jump between changed entities (`{` / `}`)

**Files:**
- Modify: `src/review.rs` (`ReviewDiff::anchors`, `pub fn anchors`, call it in `load`, tests)
- Modify: `src/app/review.rs:269-334` (`key_review`), tests near `:3843`
- Modify: `src/ui/mod.rs:288-295` (review footer hints), `README.md` review-view paragraph (the sentence starting "In the review view:")

**Interfaces:**
- Consumes: `EntityDiff` (Task 1), `review_header_len` / `review_max_scroll` (Task 3).
- Produces:
  - `ReviewDiff { …, pub anchors: Vec<usize> }` — sorted, deduplicated indices into `patch`.
  - `pub fn anchors(patch: &[String], entities: &[EntityDiff]) -> Vec<usize>`

Anchor rule (not implied by the signature): walk the patch tracking the current file from `+++ b/<path>` (or `--- a/<path>` when `+++ /dev/null`). For each `@@ -a[,b] +c[,d] @@` line (missing count = 1), record its index with the old range `a..a+b` and new range `c..c+d`. For each entity with `cosmetic == false`, the anchor is the first hunk of its file whose **new** range overlaps `lines` — or whose **old** range overlaps `old_lines` for `Deleted`. Entities with no overlapping hunk (untracked files have no patch) get no anchor.

Keys in the review view: `}` scrolls so the next anchor is the top line (`scroll = header_len + anchor`, the first such value `> scroll`, clamped to `review_max_scroll`); `{` goes to the last such value `< scroll`. No anchor in that direction → no-op.

- [ ] **Step 1: Write the failing tests.**

```rust
// src/review.rs
#[test]
fn anchors_point_at_the_hunk_of_each_logic_change() {
    let patch = parse_patch(
        "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n\
         @@ -1,3 +1,3 @@\n-x\n+y\n@@ -9,3 +9,3 @@\n-x\n+y\n\
         diff --git a/src/b.rs b/src/b.rs\n--- a/src/b.rs\n+++ /dev/null\n@@ -1,3 +0,0 @@\n-z\n").patch;
    // entities: a.rs keep Modified lines (1,3); a.rs tidy Modified cosmetic lines (5,7);
    //           a.rs fresh Added lines (9,11); b.rs legacy Deleted old_lines (1,3)
    assert_eq!(anchors(&patch, &entities), [3, 6, 12]);
}

// src/app/review.rs
#[test]
fn braces_jump_between_entity_hunks() {
    // review_app() with a ready diff whose anchors are [5, 20] and a 40-line patch; h = app.review_header_len(&view)
    // `}` → scroll h+5; `}` → h+20; `}` → stays h+20; `{` → h+5; `{` → stays h+5
}
```

- [ ] **Step 2: Run** `cargo test anchors braces_jump` — Expected: FAIL.

- [ ] **Step 3: Implement** `anchors`, set `diff.anchors = anchors(&diff.patch, &diff.semantic.entities)` in `review::load` after the semantic summary, and the two key arms in `key_review`. Add `("{/}", "entity")` to the `Mode::Review` footer hints after `("g/G", "top/end")`. In the README sentence listing review-view keys, add "`{` / `}` jump to the previous / next changed function or type" after the `g` / `G` scroll keys.

- [ ] **Step 4: Run** `cargo test` — Expected: PASS (including `tests/docs.rs`).

- [ ] **Step 5: Commit** — `git commit -am "feat: jump between changed entities in review"`

---

### Task 5: `wt diff`

**Files:**
- Modify: `src/cli.rs` (`Command::Diff`, dispatch next to `Command::Show` at `:295`, `cmd_diff`)
- Modify: `tests/cli.rs` (new test, reusing `Fixture`)
- Modify: `README.md` CLI table (row after `wt show`), Features list (one bullet)

**Interfaces:**
- Consumes: `review::load` (Tasks 2/4), `EntityDiff::{glyph, lines_label}`, `SemanticSummary::counts` (Task 1), `Workspace::{resolve_or_current, default_base}`.
- Produces: `wt diff [<query>] [--base <ref>] [--json]`.

Behaviour: resolves the worktree like `wt show` (default: current); bails with `"{name}: there is no checkout here"` like `cmd_push`. Base: `--base`, else `ws.default_base()`. Calls `review::load` (reusing its merge-base logic) and prints only the semantic part.

Text output (exact):

```text
feat/x: 3 entities vs main (+1 ~1 −1, 1 format-only)
src/lib.rs
  ~ function keep  L1–3
  − function gone  L9–11
src/new.rs
  + struct Token  L1–3
Cargo.lock  ~2 regions
not analysed: logo.png (binary)
```

Counts omit zero parts; `, N format-only` only when N > 0; an empty summary prints `{name}: no entity-level changes vs {base}`. JSON (exact keys): `{"worktree": name, "base": base, "entities": [EntityDiff…], "regions": [Regions…], "skipped": [...]}` — `EntityDiff` serialises its fields as named, `lines`/`old_lines` as `[start, end]` or `null`.

- [ ] **Step 1: Write the failing test** in `tests/cli.rs`:

```rust
#[test]
fn diff_lists_changed_entities_as_text_and_json() {
    let fx = Fixture::new().with_identity();
    // main has src/lib.rs = "fn keep() -> u32 {\n    1\n}\n"  (commit it on main first)
    fx.ok(&["new", "feat/x"]);
    let wt = fx.worktree_path("feat-x");
    // in wt: keep() body → 2, add "fn fresh() -> bool {\n    true\n}\n" (uncommitted)
    let out = fx.ok(&["diff", "feat/x"]);
    assert!(out.contains("feat/x: 2 entities vs main (+1 ~1)"), "{out}");
    assert!(out.contains("  ~ function keep  L1–3"), "{out}");
    assert!(out.contains("  + function fresh"), "{out}");
    let v = json(&fx.ok(&["diff", "feat/x", "--json"]));
    assert_eq!(v["base"], "main");
    assert_eq!(v["entities"][0]["name"], "keep");
    assert_eq!(v["entities"][0]["change"], "modified");
    assert_eq!(v["entities"][0]["lines"], serde_json::json!([1, 3]));
}
```

- [ ] **Step 2: Run** `cargo test --test cli diff_lists` — Expected: FAIL (unknown subcommand).

- [ ] **Step 3: Implement** `Command::Diff` and `cmd_diff(ctx: &Ctx, query: Option<&str>, base: Option<&str>, json: bool, out: &mut dyn Write) -> anyhow::Result<()>`; document the README row: ``| `wt diff [<query>] [--base <ref>] [--json]` | Which functions, types and sections a worktree changed since its base (committed, uncommitted and untracked), formatting-only edits marked. `--json` for scripts and agents. |`` and a Features bullet: "**Semantic diffs**: the review view and `wt diff` list the functions, types and sections that changed (via sem-core), mark formatting-only edits, and `{` / `}` jump between them."

- [ ] **Step 4: Run** `cargo test` (all, including `tests/docs.rs`), `cargo clippy --all-targets -- -D warnings`, `cargo fmt --all`, `cargo +1.100.0 check --all-targets` — Expected: all pass.

- [ ] **Step 5: Commit** — `git commit -am "feat: wt diff prints the entity-level summary"`

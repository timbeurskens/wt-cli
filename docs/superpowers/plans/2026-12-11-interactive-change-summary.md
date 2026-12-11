# Interactive Change Summary Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make the review view's change summary interactive — selecting a file or entity row shows its part of the line diff in a second pane, with mouse support in the review view — and list every changed file in the change summary everywhere.

**Architecture:** `semantic.rs` gains a per-file list (`ChangedFile`) and selectable rows (`SummaryRow`); `review.rs` indexes the line diff into files and hunks, adds untracked files to it, and cuts `Excerpt`s for a row. `App` holds the selection and the excerpt (pure state); `ui/review.rs` renders two panes and owns the summary pane's offset and mouse hit-testing in `UiState`; `tui.rs`/`runtime.rs` switch mouse capture on only while the review view is the mode.

**Tech Stack:** Rust 2024, ratatui + crossterm, sem-core, git CLI, rayon.

**Spec:** `docs/superpowers/specs/2026-12-11-interactive-change-summary.md` (terms: `GLOSSARY.md`)

## Global Constraints

- Edition 2024, MSRV 1.100; `unsafe` forbidden; public types implement `Debug`.
- `cargo build`, `cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --all` all pass after every task.
- No `unwrap()`/`expect()` on runtime paths; render code never panics at any size (tests render at 60×20; `all_modes` is rendered at tiny sizes too).
- Only `ui/theme.rs` styles (ANSI named colours); measure/truncate with `unicode-width`/`unicode-truncate` via the existing `truncate` helper.
- `App` does no I/O; background git work stays in `worker.rs`/back-ends.
- User-visible wording follows `GLOSSARY.md`: "cosmetic" (never "format only"/"format-only"), "line diff", "change summary", "entity".
- The index is never touched: untracked line diffs use `git diff --no-index`, never `git add -N`.

## Review Focus

- **Dialogs and child processes over the review** — opening a confirm/merge/follow-up dialog from the review, or suspending for `o`/`C`, must leave mouse capture off (terminal selection works, no mouse escape codes reach the editor), and returning to the review turns it back on. Test in Task 4 (`wants_mouse` per mode) plus `restore()` disabling capture.
- **Tiny terminals with a selection** — 0×0, 20×5 and 60×20 with a selected entity and an excerpt must not panic and must clamp both panes. Test in Task 3 (an extra `all_modes` fixture with a selection).
- **Reload after the selected row vanished** — `r` after a follow-up removed the selected entity falls back to "nothing selected", never a stale index into the new rows. Test in Task 3.
- **More untracked files than `semantic::MAX_FILES`** — only the first 200 get line diffs; the rest still have file rows and their excerpt says the diff is truncated. Test in Task 2.
- **Binary files and paths with spaces** — a binary file has no `---`/`+++` lines, so its section path comes from the `diff --git` line; `my logo.png` must still resolve. Test in Task 2.

---

### Task 1: Every changed file in the change summary

**Files:**
- Modify: `src/semantic.rs` (types, `load`, `read_change`, `summarize_with`, `by_file`, tests)
- Modify: `src/review.rs:105-111` (fallback summary)
- Modify: `src/cli.rs:1060-1180` (`DiffJson`, `render_diff`)
- Modify: `src/ui/review.rs` (`diff_header`, `entity_lines`, `entity_line`), `src/app/review.rs:55-85` (`review_header_len` line count)
- Modify: `src/ui/mod.rs:920-983` (`test_support::review_diff` fixture), tests in `src/ui/mod.rs`, `tests/cli.rs:466`

**Interfaces:**
- Produces (in `semantic.rs`):
  - `#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)] pub struct ChangedFile { pub path: String, pub untracked: bool, pub not_analysed: Option<String>, pub regions: usize }` — `not_analysed` is the bare reason: `"binary"`, `"too large"`, `"not a file"`, `"over the 200-file limit"` (from `MAX_FILES`), or a git error.
  - `ChangedFile::label(&self) -> Option<String>`: parts joined by `" · "` — `"untracked"` if untracked; `"binary"` for that reason, else `"not analysed (<reason>)"`. `None` when neither applies.
  - `SemanticSummary { pub entities: Vec<EntityDiff>, pub files: Vec<ChangedFile>, pub unavailable: Option<String> }` — `files` sorted by path; `Regions` and `skipped` are removed. `is_empty()` = no entities and no files.
  - `EntityDiff` gains `#[serde(skip_serializing_if = "Option::is_none")] pub old_file: Option<String>`: the old file of an entity moved across files (set for `Moved` and for edited moves reported as `Modified`), else `None`.
  - `FileGroup<'a> { pub file: &'a ChangedFile, pub entities: &'a [EntityDiff] }`; `by_file()` yields one group per entry of `files`, in order.
  - `#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub enum SummaryRow { File(usize), Entity(usize) }` (indices into `files` / `entities`) and `SemanticSummary::rows(&self) -> Vec<SummaryRow>`: each file row followed by its entity rows, in `by_file` order.

- [ ] **Step 1: Write the failing tests** in `src/semantic.rs`:
  - Update `load_covers_committed_uncommitted_renamed_untracked_and_binary_files`: replace the `skipped` assertion with
    `assert_eq!(s.files.iter().map(|f| (f.path.as_str(), f.label())).collect::<Vec<_>>(), [("logo.png", Some("untracked · binary".into())), ("src/lib.rs", None), ("src/new.rs", Some("untracked".into())), ("src/to.rs", None)]);`
    and `assert_eq!(s.entities[3].old_file.as_deref(), Some("src/from.rs"));`.
  - Update `files_over_the_cap_are_noted_not_analysed`: `s.files.len() == MAX_FILES + 5`; the last five have `not_analysed == Some("over the 200-file limit".into())`.
  - Update `chunks_collapse_into_regions_per_file`: `s.files` regions are `[("Cargo.lock", 2), ("notes.txt", 1)]`.
  - Update `a_panicking_differ_becomes_a_note`: `summarize_with(&[change("a.rs", None, Some("x\n"), Some("y\n"))], |_| panic!("boom"))` gives `unavailable == Some("semantic diff unavailable: sem-core panicked".into())`, no entities, and `files` still lists `a.rs`.
  - Rename `by_file_groups_entities_then_lists_region_only_files` → `by_file_follows_the_file_list`: files `[Cargo.lock (3 regions), a.rs, b.rs (1 region)]`, entities `[a.rs, a.rs, b.rs]` → groups `[("Cargo.lock", 0, 3), ("a.rs", 2, 0), ("b.rs", 1, 1)]`; and `s.rows() == [File(0), File(1), Entity(0), Entity(1), File(2), Entity(2)]`.
  - New `changed_file_labels`: untracked only → `"untracked"`; binary → `"binary"`; `too large` → `"not analysed (too large)"`; untracked + binary → `"untracked · binary"`; neither → `None`.

- [ ] **Step 2: Run them to make sure they fail**

Run: `cargo test --lib semantic`
Expected: compile errors (`files`, `old_file`, `rows`, `ChangedFile` unknown).

- [ ] **Step 3: Implement the summary changes in `src/semantic.rs`**
  - `read_change` returns `Result<FileChange, (String, String)>` (path, bare reason) instead of a formatted note.
  - `summarize_with` builds `files` from its `changes` (one `ChangedFile` per change, `regions` counted from `chunk` changes) before calling the differ, so a panic still lists them; it sets `unavailable` instead of `skipped`.
  - `load` adds a `ChangedFile` with `not_analysed` for every file `read_change` refused and for every file past `MAX_FILES`, marks entries whose path is in `untracked`, and sorts `files` by path.

- [ ] **Step 4: Update the consumers**
  - `src/review.rs`: the fallback sets `unavailable: Some(format!("semantic diff unavailable: {e}"))`.
  - `src/cli.rs`: `DiffJson { worktree, base, entities, files: &[ChangedFile], unavailable: Option<&str> }`; `render_diff` prints each file line as `{path}` + `  ~{n} region(s)` when `regions > 0` + `  ({label})` when labelled; the headline's `N format-only` and the entity suffix `(format only)` become `N cosmetic` / `(cosmetic)`; the `not analysed:` line is replaced by printing `unavailable` on its own line when set.
  - `src/ui/review.rs`: drop the `??` untracked lines from `diff_header` (keep the `· N untracked` count in the summary line); file rows render `  {path}` + regions + `  {label}` (dim); the skipped note becomes the `unavailable` line; `format-only`/`format only` become `cosmetic`.
  - `src/app/review.rs` `review_header_len`: entity section is `1 + files.len() + entities.len()` when `!is_empty()`, plus one line for `unavailable`; untracked lines no longer count.
  - `test_support::review_diff`: `files` = `Cargo.lock` (4 regions), `logo.png` (`not_analysed: Some("binary")`), `src/auth.rs`, `src/token_cache.rs` (`untracked: true`); `unavailable: None`.

- [ ] **Step 5: Update the rendering and CLI tests**
  - `review_view_shows_run_and_diff`: drop the `?? src/token_cache.rs` assertion; assert the screen contains `src/token_cache.rs  untracked`.
  - `review_view_lists_changed_entities`: replace `1 format-only`/`format only`/`1 file not analysed: logo.png (binary)` with `1 cosmetic`, `cosmetic`, `logo.png  binary`.
  - `tests/cli.rs::diff_lists_changed_entities_as_text_and_json`: also write an untracked `notes.bin` containing `[0u8, 1, 2]` in the worktree; assert text contains `notes.bin  (untracked · binary)` and JSON `v["files"]` has an entry with `"path": "notes.bin"`, `"untracked": true`, `"not_analysed": "binary"`.

- [ ] **Step 6: Run the full suite**

Run: `cargo test && cargo clippy --all-targets -- -D warnings && cargo fmt --all --check`
Expected: all pass (including `review_header_len_matches_rendered_header`).

- [ ] **Step 7: Commit**

```bash
git add src/semantic.rs src/review.rs src/cli.rs src/ui/review.rs src/app/review.rs src/ui/mod.rs tests/cli.rs
git commit -m "feat: the change summary lists every changed file"
```

---

### Task 2: Line diff index, untracked line diffs and excerpts

**Files:**
- Modify: `src/git/runner.rs` (new method + test)
- Modify: `src/review.rs` (`ReviewDiff`, `parse_patch`, `load`, `anchors`, new `excerpt`, tests)

**Interfaces:**
- Consumes: `SummaryRow`, `ChangedFile`, `EntityDiff::old_file` (Task 1).
- Produces:
  - `Git::run_accepting<I, S>(&self, args: I, codes: &[i32]) -> Result<String>` — stdout when git exits 0 or with one of `codes`, else the same `Error::Git` as `run`.
  - `review.rs`: `#[derive(Debug, Clone, Default, PartialEq, Eq)] pub struct PatchFile { pub old_path: String, pub path: String, pub lines: Range<usize>, pub hunks: Vec<PatchHunk> }` and `pub struct PatchHunk { pub lines: Range<usize>, pub old: (usize, usize), pub new: (usize, usize) }` (same derives); `ReviewDiff` gains `pub sections: Vec<PatchFile>`, filled by `parse_patch` over the kept (capped) lines.
  - `#[derive(Debug, Clone, Default, PartialEq, Eq)] pub struct Excerpt { pub ranges: Vec<Range<usize>>, pub lines: usize }` — sorted, merged ranges into `patch`; `lines` = their total length; empty when the row has no lines in `patch`.
  - `pub fn excerpt(diff: &ReviewDiff, row: SummaryRow) -> Excerpt`.

- [ ] **Step 1: Write the failing tests**
  - `src/git/runner.rs` `run_accepting_returns_stdout_for_listed_exit_codes`: in a temp dir with files `a` (`"x\n"`) and `b` (`"y\n"`), `git.run(["diff", "--no-index", "a", "b"])` is `Err`, `git.run_accepting(["diff", "--no-index", "a", "b"], &[1])` is `Ok` containing `"+y"`.
  - `src/review.rs` `parse_patch_indexes_files_and_hunks`: a patch with a modified `src/a.rs` (two hunks), a deleted `old.rs` (`+++ /dev/null`), a renamed `from.rs` → `to.rs` (one hunk), and `Binary files a/my logo.png and b/my logo.png differ` → `sections` `(old_path, path, hunks.len())` are `[("src/a.rs","src/a.rs",2), ("old.rs","old.rs",1), ("from.rs","to.rs",1), ("my logo.png","my logo.png",0)]`, each `lines` ending where the next `diff --git` starts.
  - `excerpt_of_a_file_is_its_whole_section` (`SummaryRow::File`, including the binary file).
  - `excerpt_of_an_entity_is_its_overlapping_hunks_under_the_file_header`: `src/a.rs` hunks `@@ -1,3 +1,3 @@` and `@@ -10,4 +10,5 @@`; a modified entity with `lines: Some((11, 12))` → `ranges == [header_range, second_hunk_range]`.
  - `moved_entity_shows_both_sides`: entity `file: "b.rs"`, `lines: Some((1, 3))`, `old_file: Some("a.rs")`, `old_lines: Some((5, 7))` → ranges cover `a.rs`'s header + overlapping hunk and `b.rs`'s header + overlapping hunk, in patch order.
  - `deleted_entity_uses_its_old_range`: `lines: None`, `old_lines: Some((10, 12))` → the second hunk of `src/a.rs` only, under its header.
  - `entity_without_lines_in_the_patch_gives_an_empty_excerpt`: entity in a file not in `sections` → `Excerpt::default()`.
  - Extend `diff_covers_commits_uncommitted_and_untracked_work`: `patch` contains `+++ b/<untracked file>` and `+<its first line>`; `git diff --cached --name-only` in the worktree is empty afterwards.
  - `untracked_line_diffs_are_capped`: `semantic::MAX_FILES + 1` untracked one-line files → `diff.truncated` and the last file's `+++ b/…` line is not in `patch`.

- [ ] **Step 2: Run them to make sure they fail**

Run: `cargo test --lib review:: runner::`
Expected: compile errors (`run_accepting`, `sections`, `excerpt`, `Excerpt` unknown).

- [ ] **Step 3: Implement `Git::run_accepting`** next to `run`/`try_run`, sharing `execute` and `failure`.

- [ ] **Step 4: Implement the index and excerpts in `src/review.rs`**
  - `parse_patch` builds `sections`: a section starts at each `diff --git` line with both paths from that line, split at its last `" b/"`; `--- a/X` sets `old_path`, `+++ b/Y` sets `path`; a `/dev/null` side keeps the other side's path; only header lines before the first hunk set paths (a removed line can look like `--- a/…`). Hunks come from `hunk_ranges`.
  - `anchors` is re-implemented on `sections` (its tests stay unchanged).
  - `load`: for the first `semantic::MAX_FILES` untracked files, in parallel (`rayon`), `git.run_accepting(["diff", "--no-index", "--no-color", "--no-ext-diff", "--no-textconv", "--src-prefix=a/", "--dst-prefix=b/", "--", "/dev/null", file], &[1])`; append the outputs, in untracked order, to the tracked diff text before `parse_patch`; a failing file is left out. More untracked files than that sets `truncated`.
  - `excerpt`: a file row is the section whose `path` equals the file's path. An entity takes the hunks of the section with `path == file` whose `new` overlaps `lines`, plus those of the section with `old_path == old_file.unwrap_or(file)` whose `old` overlaps `old_lines` (overlap as in `anchors`). Each section with a chosen hunk contributes `section.lines.start..first_hunk.lines.start` (its header) and the chosen hunks; ranges sorted, deduplicated and merged.

- [ ] **Step 5: Run the full suite**

Run: `cargo test && cargo clippy --all-targets -- -D warnings && cargo fmt --all --check`
Expected: all pass.

- [ ] **Step 6: Commit**

```bash
git add src/git/runner.rs src/review.rs
git commit -m "feat: line diffs for untracked files and per-row excerpts"
```

---

### Task 3: Two-pane review view with a selection

**Files:**
- Modify: `src/semantic.rs` (`RowId`, `row_id`, `find_row` + test)
- Modify: `src/app/review.rs` (`ReviewView`, `enter_review`, `apply_diff`, `key_review`, `review_max_scroll`; remove `review_header_len`)
- Modify: `src/ui/review.rs` (two panes), `src/ui/mod.rs` (`UiState`, `draw`, review footer hints, fixtures, tests)
- Modify: `src/review.rs` (remove `anchors`, its tests and `ReviewDiff::anchors`)
- Modify: `README.md:156-161` (review keys prose)
- Test: `src/app/mod.rs` (review tests), `src/ui/mod.rs`

**Interfaces:**
- Consumes: `SemanticSummary::rows`, `SummaryRow`, `review::excerpt`, `Excerpt` (Tasks 1–2).
- Produces:
  - `semantic.rs`: `#[derive(Debug, Clone, PartialEq, Eq)] pub enum RowId { File(String), Entity { file: String, kind: String, name: String } }`; `SemanticSummary::row_id(&self, row: SummaryRow) -> RowId`; `SemanticSummary::find_row(&self, id: &RowId) -> Option<usize>` (index into `rows()`).
  - `ReviewView` gains `pub selected: Option<usize>` (index into `rows()`), `pub excerpt: Option<Excerpt>` (`Some` exactly when `selected` is), `pub reselect: Option<RowId>`; `scroll` is now the diff pane's first visible line.
  - `ui/review.rs`: `#[derive(Debug, Default)] pub struct ReviewPanes { pub summary: Rect, pub diff: Rect, pub offset: usize, pub first_row: usize, pub rows: usize, pub followed: Option<usize> }`, stored as `UiState::review`; `render(frame, area, app, view, panes: &mut ReviewPanes)`.

- [ ] **Step 1: Write the failing App tests** in `src/app/mod.rs` (reuse `review_app`, `ch`, `press`, `view_key`, `Msg::Diff`; feed `crate::ui::test_support::review_diff()`, making `test_support` `pub(crate)` if needed). Its rows are `[File(Cargo.lock), File(logo.png), File(src/auth.rs), Entity(refresh), Entity(normalize, cosmetic), File(src/token_cache.rs), Entity(TokenCache)]`.
  - Replace `braces_jump_between_entity_hunks` with `braces_select_non_cosmetic_entities`: `}` from nothing → row 3; `}` → row 6 (skips 4); `}` → stays 6; `{` → row 3; `{` → stays 3.
  - `selecting_narrows_the_diff_and_esc_clears_then_closes`: `j` → `selected == Some(0)`, `excerpt == Some(review::excerpt(&diff, rows[0]))`, `scroll == 0`; `k` at row 0 stays 0; `Esc` → `selected == None`, `excerpt == None`, still `Mode::Review`; `Esc` → `Mode::Normal`.
  - `scroll_keys_move_the_diff_pane_and_clamp`: `Space` → `scroll == REVIEW_PAGE` (clamped to `review_max_scroll`); `g` → 0; `G` → `review_max_scroll`; with a selection, the max is `excerpt.lines + 1`.
  - `reload_keeps_the_selection_when_the_row_is_still_there`: select row 3, `r`, feed the same diff → `selected == Some(3)`; select row 6, `r`, feed a diff without `TokenCache` → `selected == None`, `excerpt == None`.
  - `moving_through_the_queue_resets_the_selection`: select a row, `n` → the new view has `selected == None`.

- [ ] **Step 2: Run them to make sure they fail**

Run: `cargo test --lib app::`
Expected: compile errors (`selected`, `excerpt`, `reselect` unknown).

- [ ] **Step 3: Implement the App side**
  - `RowId`/`row_id`/`find_row` in `semantic.rs` with a round-trip test `row_ids_find_their_row_again`.
  - `enter_review(key, reselect: Option<RowId>)`: `r` passes the current row's id; every other caller passes `None`. `apply_diff` resolves `reselect` with `find_row` and selects it.
  - One helper sets `selected`, recomputes `excerpt` from `review::excerpt` and resets `scroll` to 0.
  - Keys: `j`/`↓` next row (from nothing → 0, clamped at the last); `k`/`↑` previous (clamped at 0); `{`/`}` previous/next `Entity` row whose entity is not cosmetic (from nothing: first/last); `Space`/`PgDn`/`Ctrl-d` and `PgUp`/`Ctrl-u` ± `REVIEW_PAGE`; `g`/`Home` 0; `G`/`End` max; `Esc` clears a selection, else closes; `q` closes.
  - `review_max_scroll`: `excerpt.lines + 1` with a selection, else `patch.len() + 1`; `review_header_len` is deleted.
  - Remove `review::anchors`, `ReviewDiff::anchors` and their tests.

- [ ] **Step 4: Write the failing UI tests** in `src/ui/mod.rs`:
  - Replace `review_header_len_matches_rendered_header` and `review_view_scrolls_into_the_patch_and_clamps` with `diff_pane_scrolls_the_line_diff_and_clamps` (same 100-line fixture: at `scroll` 60 the screen shows `+line 60` and still shows `vs main`, since the summary pane no longer scrolls with the diff; at 10 000 it shows `+line 99` and `diff truncated`).
  - `review_view_has_summary_and_diff_panes` (120×40): contains `Review 2/2 feat/login`, `line diff`, `src/token_cache.rs  untracked`, `+fn refresh() -> Result<Token> {}`.
  - `selecting_an_entity_titles_the_diff_pane`: `selected = Some(3)` with its excerpt → screen contains `src/auth.rs · function refresh`; selecting row 2 → title `src/auth.rs`.
  - `an_entity_past_the_cap_points_to_the_editor`: `truncated = true` and an empty excerpt → `beyond the truncated diff — o opens the worktree in your editor`; not truncated → `no line diff for this entry`.
  - `summary_pane_follows_the_selection`: 40 entities in one file, `selected` = the last row, 60×20 → its entity name is on screen.
  - `all_modes` gains a review fixture with `selected: Some(3)` and its excerpt (the existing tiny-size render test then covers it).

- [ ] **Step 5: Implement the two panes in `src/ui/review.rs`**
  - Layout: `area.width >= WIDE_LAYOUT_MIN_WIDTH` → horizontal `Percentage(40)` / `Fill(1)`, else vertical `Percentage(40)` / `Fill(1)`.
  - Summary block: today's ` Review {pos}{name} ` title; content = run lines, the changes line, commits, then the change summary with one line per row, the selected row patched with `theme::selected()`. `summary_lines(app, view, width) -> (Vec<Line<'static>>, usize)` returns the lines and the index of the first row line (stored in `panes.first_row`, and `panes.rows = rows().len()`).
  - Offset: when `view.selected != panes.followed`, move `panes.offset` the least amount that puts the selected row line in view and set `followed`; always clamp `offset` to `lines.len().saturating_sub(height)`.
  - Diff block: title `line diff`, `{path}` or `{path} · {kind} {name}` (truncated to the width); bottom border = today's action hints. No selection → today's patch window and truncation trailer; a selection → the excerpt's lines windowed by `scroll`, or the empty-excerpt note from Step 4.
  - Store `panes.summary`/`panes.diff` (the inner rects) for Task 4.
  - `ui/mod.rs`: `UiState { list, review: ReviewPanes }`; `draw` passes `&mut ui.review`; review footer hints become `[("j/k", "select"), ("{/}", "entity"), ("space/pgup", "scroll"), ("o", "editor"), ("C", "claude"), ("r", "reload"), ("esc", "back")]`.

- [ ] **Step 6: Update `README.md`** — the review-view sentence becomes: "`j` / `k` select a file or entity in the change summary and show its line diff, `Esc` shows the whole line diff again; `Space` / `PgDn`, `PgUp`, `g` / `G` scroll the line diff; `{` / `}` select the previous / next changed entity; …" (rest unchanged).

- [ ] **Step 7: Run the full suite**

Run: `cargo test && cargo clippy --all-targets -- -D warnings && cargo fmt --all --check`
Expected: all pass, including `tests/docs.rs`.

- [ ] **Step 8: Commit**

```bash
git add src/semantic.rs src/app/review.rs src/app/mod.rs src/ui/review.rs src/ui/mod.rs src/review.rs README.md
git commit -m "feat: select a file or entity in the review to see its line diff"
```

---

### Task 4: Mouse in the review view

**Files:**
- Modify: `src/tui.rs` (mouse capture), `src/runtime.rs:128-140` and the event loop
- Modify: `src/app/review.rs` (`ReviewMouse`, `wants_mouse`, `handle_mouse`), `src/app/mod.rs` (re-export, tests)
- Modify: `src/ui/review.rs` (`ReviewPanes::mouse` + tests)
- Modify: `README.md` (review section)

**Interfaces:**
- Consumes: `ReviewPanes` (Task 3), the selection helper from Task 3.
- Produces:
  - `#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub enum ReviewMouse { Select(usize), ScrollDiff(isize) }` (exported from `app`).
  - `App::wants_mouse(&self) -> bool` — `true` exactly in `Mode::Review`.
  - `App::handle_mouse(&mut self, action: ReviewMouse) -> Vec<Effect>` — `Select(i)` selects row `i` (ignored when out of range), `ScrollDiff(n)` moves `scroll` by `n` clamped to `0..=review_max_scroll`; ignored outside `Mode::Review`.
  - `ReviewPanes::mouse(&mut self, event: crossterm::event::MouseEvent) -> Option<ReviewMouse>` — left button down on a row line of the summary pane → `Select(offset + y - summary.y - first_row)` when that is `< rows`; wheel over the summary pane moves `offset` by `WHEEL_LINES` (= 3) and returns `None`; wheel over the diff pane → `ScrollDiff(±3)`; anything else `None`.
  - `Tui::set_mouse(&mut self, on: bool) -> io::Result<()>` — enables/disables `crossterm` mouse capture when it changes; remembered across `suspend`/`resume`.

- [ ] **Step 1: Write the failing tests**
  - `src/app/mod.rs` `mouse_selects_and_scrolls_in_the_review`: in a loaded review, `handle_mouse(Select(2))` → `selected == Some(2)`; `Select(99)` leaves it; `ScrollDiff(-3)` at 0 stays 0; `ScrollDiff(3)` → 3.
  - `src/app/mod.rs` `mouse_is_wanted_only_in_the_review_view`: `false` in `Mode::Normal`; `true` after `R`; `false` after `d` opens the remove confirm from the review; `false` after `c` opens the follow-up prompt.
  - `src/ui/mod.rs` `review_panes_map_clicks_and_wheel`: render the review fixture at 120×40 into a `UiState`; a left click on the line `panes.summary.y + (panes.first_row - panes.offset) as u16` → `Some(Select(0))`; a click on the commit line → `None`; wheel down over `panes.diff` → `Some(ScrollDiff(3))`; with a 40-entity summary at 60×20, wheel down over the summary → `None` and `panes.offset` grew by 3.

- [ ] **Step 2: Run them to make sure they fail**

Run: `cargo test --lib`
Expected: compile errors (`ReviewMouse`, `wants_mouse`, `handle_mouse`, `mouse` unknown).

- [ ] **Step 3: Implement** `ReviewMouse`, `wants_mouse`, `handle_mouse` (reusing Task 3's selection helper) and `ReviewPanes::mouse`.

- [ ] **Step 4: Wire the terminal**
  - `tui.rs`: a `mouse: bool` field; `set_mouse` executes `EnableMouseCapture`/`DisableMouseCapture` only on change while active; `resume` re-enables it when `mouse` is set; `restore()` also runs `DisableMouseCapture` (harmless when off), so suspend, drop and the panic hook all release it. Update the module doc's list of what TUI mode enables.
  - `runtime.rs`: `Event::Mouse(m) if self.app.wants_mouse()` → `self.ui.review.mouse(m)` then `self.app.handle_mouse(action)` for a returned action; a mouse event always redraws. After handling each event and message batch, call `self.tui.set_mouse(self.app.wants_mouse())?` before drawing.

- [ ] **Step 5: Update `README.md`** — in the review-view sentence add: "a click selects a row and the mouse wheel scrolls the pane under the pointer (while the review is open `wt` captures the mouse; hold Shift — Option in iTerm2 — to select text)".

- [ ] **Step 6: Run the full suite and try it**

Run: `cargo test && cargo clippy --all-targets -- -D warnings && cargo fmt --all --check`
Expected: all pass. Then run `cargo run` in a repo with a finished Claude run, press `R`, click a few rows, scroll both panes, press `d` and check that text can be selected with the mouse in the dialog, then `o` and check the editor receives no mouse escape codes.

- [ ] **Step 7: Commit**

```bash
git add src/tui.rs src/runtime.rs src/app/review.rs src/app/mod.rs src/ui/review.rs src/ui/mod.rs README.md
git commit -m "feat: mouse selection and wheel scrolling in the review view"
```

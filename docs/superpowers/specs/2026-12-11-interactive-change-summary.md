# Interactive change summary

Agreed in a grilling session on 2026-12-11. Terms follow `GLOSSARY.md`.

## Change summary (review view and `wt diff`)

- Every changed file gets a file row, marked `untracked`, `binary` or
  `not analysed (<reason>)` where it applies. The separate untracked list
  and the "not analysed" note go away — in the review, in `wt diff` and in
  `wt diff --json`.
- Untracked files get a line diff that shows them wholly added, made with
  `git diff --no-index` (the index is never touched).
- User-visible "format only" / "format-only" becomes "cosmetic".

## Review view

- Two panes: summary pane (run status, prompt, run summary, commits, then
  the change summary) and diff pane (only the line diff). Side by side
  40/60 when wide, stacked when narrow with the summary pane on top.
- The diff pane's title says what it shows: `line diff`, `<file>`, or
  `<file> · <entity type> <name>`.
- File rows and entity rows are selectable, cosmetic entities included;
  commit rows are not.
- Nothing selected when an entry opens: the diff pane shows the whole line
  diff. Selecting a file shows that file's line diff. Selecting an entity
  shows the whole hunks overlapping its range: the new range for added and
  modified, the old range for deleted, both for moved, renamed and
  reordered; each file's header lines stay above its hunks.
- Excerpts are cut from the already-loaded line diff. When the entry lies
  past the 20,000-line cap the pane says so and points to `o`.
- Esc clears the selection; a second Esc closes the review.
- Moving to another review entry resets the selection; `r` keeps it when
  the same file or entity (file + entity type + name) is still there.

## Keys and mouse

- `j`/`k` (↓/↑) move the selection; the summary pane keeps it visible.
- `Space`/`PgDn`/`PgUp`/`Ctrl-d`/`Ctrl-u` and `g`/`G` scroll the diff pane.
- `{`/`}` select the previous / next non-cosmetic entity.
- Mouse capture only while the review view is open: a click selects a
  row; the wheel scrolls the pane under the pointer (the summary pane may
  scroll away from the selection). Mouse events are ignored while a dialog
  is open over the review.
- Keymap hints and the README are updated.

## Out of scope

No `wt diff --entity`, no horizontal scrolling, no mouse in the main list
or in forms.

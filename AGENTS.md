# AGENTS.md

Guidance for coding agents working on `wt`, a ratatui TUI + CLI for managing
git worktrees. Read `README.md` (especially **Design**) and the layering
diagram in `src/lib.rs` before making non-trivial changes.

## Commands

```sh
cargo build
cargo test                                   # unit, CLI, headless TUI and docs tests (needs git)
cargo clippy --all-targets -- -D warnings    # pedantic lints are configured in Cargo.toml
cargo fmt --all
```

All four must pass before a change is done. Do not silence lints with
`#[allow]` unless the lint is genuinely wrong for that line.

## Core principles

1. **Reuse before writing.** Search the codebase for an existing function,
   type, style, widget helper or test helper before adding one. Extend an
   existing abstraction rather than creating a parallel one. If logic exists
   in two places, factor it out instead of adding a third copy.
2. **Minimal diffs.** Change only what the task needs. No drive-by
   refactors, renames, reformatting of untouched code or speculative
   generalisation. Match the surrounding style.
3. **Crates over custom code.** Prefer a well-known crate (and the crates
   already in `Cargo.toml`) over hand-rolled utilities: `tui-input` for text
   fields, `nucleo-matcher` for fuzzy matching, `jiff` for time,
   `unicode-width` / `unicode-truncate` for display width, `shell-words` /
   `shellexpand` / `path-clean` for commands and paths, `tempfile` for atomic
   writes, `open` for URLs. Only hand-roll when no reasonable crate fits.
4. **Comments only when needed.** Write `///` / `//!` doc comments for public
   items and modules. Otherwise add a comment only to explain a non-obvious
   *why* (an invariant, a workaround, a git quirk). Never narrate what the
   code does, and never leave commented-out code or change-log comments.

## Architecture (keep the layers)

Lower layers never depend on higher ones:

```text
main.rs / cli.rs           entry points (TUI + scriptable subcommands)
runtime.rs / worker.rs     event loop, terminal, background git jobs   (I/O)
ui/*                       pure rendering of `App` into a ratatui Frame
app/*                      pure state machine: keys/messages -> state + effects
workspace.rs               blocking façade combining repo + config + metadata
git/*, meta/*, config.rs   git plumbing, metadata store, configuration
claude.rs, compose.rs, github.rs, merge.rs, review.rs, semantic.rs, sync.rs   feature back-ends
model.rs, error.rs, fuzzy.rs, timefmt.rs, shell.rs, fsutil.rs   leaf utilities
```

- `App` (`src/app/mod.rs`) is an Elm-style state machine: `handle_key`,
  `handle_paste` and `handle_msg` mutate state and return `Vec<Effect>`
  (`src/app/action.rs`). They never do I/O, spawn processes or read the
  clock — time comes in through `Msg`.
- `Effect`s are executed at the edge: git work on the rayon pool in
  `worker.rs` (reporting back as `Msg` over a channel), terminal-bound work
  (editor, shell, clipboard) on the main thread in `runtime.rs`.
- The CLI and the TUI share logic through `workspace.rs` and the back-end
  modules. A new feature should be reachable from both where it makes sense,
  without duplicating the implementation.

## Rust TUI best practices

### State and rendering

- Rendering is a pure function of state: `ui::draw(frame, &App, &mut UiState)`.
  Never mutate `App`, do I/O or block inside render code. `UiState` holds
  only render-derived state (scroll offsets, list state).
- Compute derived data (filtered/sorted lists, counts) in `App` when state
  changes (see `App::rebuild_view`), not on every frame.
- Keep draw functions small and composable: one function per region
  (`ui/list.rs`, `ui/detail.rs`, `ui/popup.rs`, …), each taking a `Rect`.
- Lay out with `Layout` and `Constraint`; never hard-code coordinates. Every
  screen must work at narrow sizes (the tests render at 60×20) and must not
  panic on tiny or zero-sized areas — use `saturating_sub` and clamp.
- Measure text with `unicode-width` and truncate with `unicode-truncate`,
  never with `str::len()` or byte slicing.
- Use the shared palette and styles in `ui/theme.rs`. Stick to ANSI named
  colours and modifiers so the UI follows the user's terminal theme; do not
  introduce RGB colours or ad-hoc styles.
- Reuse the existing popup, form and list helpers instead of building new
  widget scaffolding.

### Event loop and responsiveness

- The main thread only handles input, applies messages and draws. Anything
  that can block (git, `gh`, file system scans, child processes) runs in
  `worker.rs` and reports back as a `Msg`.
- Keep loading state explicit (`model::Load`) so the UI can show progress
  and partial results instead of freezing.
- Background git commands must not take locks the user's own git commands
  would contend with (`GIT_OPTIONAL_LOCKS=0`, see `git/runner.rs`).

### Terminal hygiene

- The terminal is owned by the RAII guard in `tui.rs`; it is restored on
  drop and on panic. Do not call `enable_raw_mode` / alternate-screen
  functions anywhere else.
- Suspend the TUI around interactive child processes (editor, shell) and
  resume afterwards; never print to stdout/stderr while the TUI is active.
- No `unwrap()` / `expect()` on fallible runtime paths; propagate with
  `?` (`anyhow` at the binary edge, `thiserror` types in `error.rs`) and
  surface user-facing failures as toasts.

### Key bindings

- All key bindings live in `src/app/keymap.rs` (`BINDINGS`). Add or change
  keys there, keep the key handler in agreement, and update the
  `## TUI keys` table in `README.md` — `tests/docs.rs` enforces this.
- New subcommands and long flags must be documented in `README.md` (also
  checked by `tests/docs.rs`).

## Testing

- Test state transitions as plain unit tests on `App`: feed keys / `Msg`s,
  assert on state and returned `Effect`s. No terminal or repository needed.
- Test rendering with ratatui's `TestBackend`; reuse the helpers in
  `tests/tui_headless.rs` and the existing render helper in `ui/mod.rs`.
- Worker jobs are plain blocking functions returning a `Msg`; test them
  directly against a throwaway repository (`tempfile`), reusing the existing
  `git` test helper with isolated config (`GIT_CONFIG_GLOBAL=/dev/null`).
- Add or update tests alongside behaviour changes; reuse existing fixtures
  rather than writing new setup code.

## Conventions

- Edition 2024, MSRV 1.100 — do not use newer language or std features.
- `unsafe` is forbidden; public types derive or implement `Debug`.
- Metadata files are written atomically (temp file + rename) via the
  existing store code; do not write them directly.

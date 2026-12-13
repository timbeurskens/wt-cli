# TUI visual redesign

Agreed in a grilling session on 2026-12-13. Terms follow `GLOSSARY.md`;
the colour decision is recorded in
`docs/adr/0001-truecolor-theme-with-ansi-fallback.md`.

Scope: every TUI screen. Out of scope: CLI subcommand output, Nerd Font
icons, line numbers in the diff pane.

## Theme

- Catppuccin through the `catppuccin` crate: Mocha on dark terminals, Latte
  on light. Light/dark comes from an OSC 11 query (`terminal-colorsaurus`)
  before raw mode; no answer means dark.
- Config key `theme = "auto" | "dark" | "light" | "ansi"`, default `auto`.
  `auto` uses truecolor when `COLORTERM` is `truecolor`/`24bit`, else
  `ansi`. `ansi` is the previous ANSI-16 mapping. `NO_COLOR` keeps only
  modifiers.
- Render code uses only role-based styles from `ui/theme.rs`. The theme is
  chosen once at startup and stored process-wide; when unset (tests) the
  ANSI mapping applies.
- The terminal background is never painted; only surfaces are tinted
  (header and footer bars, selected row, popups, chips, input fields).
- Roles (truecolor): accent / focused border lavender, links blue, fuzzy
  matches yellow + underline, branch mauve, tags pink, shas peach.
  Workflow states: active green, review sapphire, blocked red, planned blue,
  paused yellow, done overlay1. Git status: staged green, modified yellow,
  untracked mauve, conflicts red, ahead teal, behind maroon. Muted text
  overlay1, labels subtext0, surfaces mantle / surface0.
- Glyphs stay plain Unicode; existing glyphs are harmonised.

## Main screen

- One outer rounded frame around list and detail, split by a divider
  (`┬ │ ┴` side by side, `├─┤` stacked) with pane titles set into the
  border. The focused pane's title is accent + bold, the other muted.
- Header: full-width `mantle` bar. Left: ` wt ` pill, repo name in bold,
  workflow state counts. Right: background spinner, running Claude count
  `✻ n`, muted `sort smart`. The filter input replaces the counts while
  filtering.
- Footer: `mantle` bar, keys as chips (accent bold on `surface0`),
  descriptions in subtext. A toast takes over the footer as a pill tinted by
  its level. ANSI: plain accent keys, icon + coloured toast text.
- List: two-line card rows. Line 1: glyph, name, badges, age. Line 2:
  purpose, muted and indented, or a muted `no purpose` placeholder.
- Selected row: `surface0` tint over both lines, accent `▌` bar, bold
  name, badges keep their colours. ANSI: bar + bold, no reverse. The bar is
  muted when the list is not focused.
- Detail pane: hero (name bold, state pill, PR and Claude badges, `main
  worktree` marker, purpose as subtitle), then sections with a heading and a
  thin rule: Git, Metadata (tags as chips, link, created/updated), Notes,
  Recent commits (sha, age, subject columns).
- Empty, no-match and loading states: centred block with a large muted
  glyph, a one-line message and the relevant key as a chip.

## Popups, forms and help

- Dimmed backdrop; popup body painted `mantle`; rounded accent border;
  1 row / 2 columns padding; title as a pill in the top border; hints as
  chips in the bottom border.
- Forms: focused field gets the `▌` bar and an accent label; inputs are
  `surface0` fields; checkboxes `[✓]` / `[ ]`; warnings as a tinted callout.
- Help: near-fullscreen, sections flow into as many columns as fit with keys
  as chips; below ~80 columns a single scrolling column.

## Review view

- Same hybrid frame. Summary pane sections with heading rules (`Claude`,
  `Changes`, `Entities`); entities drawn as a tree (`├─` / `└─`).
- Diff pane: added / removed lines get a green / red background tint in
  truecolor; ANSI keeps foreground colours.
- All action hints move to the footer.

## Delivery

1. Theme engine (config key, detection, `NO_COLOR`, global theme, roles).
2. Main screen.
3. Popups, forms and help.
4. Review view.

Each step: before/after tmux capture for sign-off; `cargo test`, `clippy`,
`fmt` pass; headless tests change only where they assert on chrome.

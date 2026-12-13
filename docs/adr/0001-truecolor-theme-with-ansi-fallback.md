# Truecolor theme with an ANSI fallback

The TUI used to restrict itself to the 16 ANSI named colours so it would follow the user's terminal theme. We now render with a Catppuccin palette (Mocha on dark backgrounds, Latte on light, detected with an OSC 11 query) when the terminal supports truecolor, because a designed palette with tinted surfaces gives a much more polished look than ANSI-16 allows. The terminal's own background is never painted, only surfaces (header bar, selected row, popups, chips), so transparency and custom backgrounds keep working.

## Consequences

- Code refers only to the role-based styles in `ui/theme.rs`; no raw `Color` appears outside it, so the palette can be swapped.
- Every role has an ANSI-16 mapping, used when the terminal lacks truecolor or `theme = "ansi"` is set; `NO_COLOR` drops colour entirely and keeps only modifiers.
- The theme is chosen once at startup and held process-wide rather than threaded through every draw function; tests that do not set one render with the ANSI mapping.

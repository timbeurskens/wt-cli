# wt

A terminal UI for managing **git worktrees** together with **why they exist**
and **where they are in your workflow**.

`git worktree` makes it cheap to keep several branches checked out at once —
a feature, a hotfix, a review, an experiment. After a week you have eight
directories and no idea which ones still matter. `wt` keeps a purpose, a
workflow state, tags, a link and notes next to every worktree, shows them
together with live git status, and lets you jump into any of them with one
key.

The screen shows a header with per-state counts, the worktree list on the
left, a detail pane (purpose, tags, link, git status, recent commits, notes)
on the right — stacked vertically on narrow terminals — and context-sensitive
key hints at the bottom.

## Features

- **Purpose & workflow state** per worktree: `active`, `review`, `blocked`,
  `planned`, `paused`, `done` — plus tags, an issue/PR link, free-form notes
  (edited in your `$EDITOR`) and pinning.
- **Live git status** for every worktree, loaded in parallel in the
  background: staged / modified / untracked / conflicted counts,
  ahead/behind upstream, recent commits.
- **Smart sort**: pinned first, then by state (active → done), then by most
  recent activity. Also sort by recency, name or state.
- **Fuzzy filter** (`/`) over name, branch, purpose, tags, state and path.
- **Create** worktrees with branch suggestions; paths follow a configurable
  template. **Remove** (optionally with the branch), **lock**, **prune**.
- **Git without leaving the list**: switch (or create) the branch of a
  worktree (`b`), push (`O`), pull (`U`) and rebase onto the base branch
  (`B`). A pull or rebase that conflicts is aborted, so nothing is left
  half-done.
- **Jump**: press Enter and your shell `cd`s into the worktree (with the
  shell integration). Open an editor or a shell in a worktree, copy its path
  (OSC 52, works over SSH), open its link in the browser.
- **Claude Code runs**: press `c` to give [Claude Code](https://claude.com/claude-code)
  a prompt in the selected worktree. It runs headless in the background —
  even after you quit `wt` — and its status (running, done, failed) shows
  in the list, the header and the detail pane. `C` continues the session
  interactively.
- **Review**: `R` shows any worktree's full diff against the base branch
  and steps through the review queue — finished Claude runs, then every
  worktree with changes. Accept, follow up, dismiss or discard each one
  without leaving the keyboard.
- **Semantic diffs**: the review view and `wt diff` list the functions,
  types and sections that changed (via sem-core), mark cosmetic edits
  (whitespace, layout, comments), and `{` / `}` jump between them.
- **Merge between worktrees** (`m`, `wt merge`): land a worktree's branch in
  another worktree locally — merge commit, fast-forward or squash. Works in
  repositories without any remote; conflicts are rolled back.
- **Pull requests and CI** via the GitHub CLI: PR number, state, review
  decision and check status per worktree, a suggested workflow state (`a`),
  and one-key cleanup of merged worktrees (`M`, `wt clean`).
- **Commit messages and PRs in your style**: give Claude style
  instructions (`commit_instructions`, `pr_instructions`) and it writes the
  commit messages and pull requests `wt` creates.
- **Scriptable CLI** for everything (`wt list --json`, `wt new`, `wt set`, …).

## Install

```sh
cargo install --path .
```

Requires `git` ≥ 2.36 on `PATH` and Rust ≥ 1.100 to build.

### Shell integration

A child process cannot change its parent shell's directory, so `wt` ships a
tiny wrapper function. Add one line to your shell's startup file:

```sh
# ~/.zshrc
eval "$(wt init zsh)"

# ~/.bashrc
eval "$(wt init bash)"

# ~/.config/fish/config.fish
wt init fish | source
```

The wrapper runs `wt --cd-file <tmp> "$@"` and `cd`s into whatever path `wt`
wrote there: the worktree chosen with Enter in the TUI, or the target of
`wt go` / `wt new`. Exit codes are preserved.

Shell completions: `wt completions zsh > ~/.zfunc/_wt` (also `bash`, `fish`,
`elvish`, `powershell`).

## TUI keys

Run `wt` anywhere inside a repository. Press `?` for this table in-app.

| Keys | Action |
|---|---|
| **Navigate** | |
| `j` / `↓`, `k` / `↑` | Move down / up |
| `g` / `Home`, `G` / `End` | Go to top / bottom |
| `Ctrl-d` / `PgDn`, `Ctrl-u` / `PgUp` | Page down / up |
| `Enter` | `cd` into the worktree and exit |
| **Worktree** | |
| `n` | New worktree |
| `d` / `Delete` | Remove worktree (`f` force, `b` also delete branch) |
| `l` | Lock / unlock |
| `o` | Open in editor |
| `t` | Open a shell here |
| `y` | Copy path to clipboard |
| `u` | Open link |
| `P` | Prune stale worktrees and orphaned metadata |
| **Git** | |
| `b` | Switch to another branch (or create one) |
| `U` | Pull from the upstream branch |
| `O` | Push to the remote (publishes a new branch; after a rebase forces with a lease) |
| `B` | Rebase onto the base branch (`default_base`) |
| **Organize** | |
| `e` | Edit purpose, state, tags, link |
| `N` | Edit notes in your editor |
| `s` | Pick state |
| `>` / `.`, `<` / `,` | Next / previous state |
| `p` | Pin / unpin |
| **Claude** | |
| `c` | Run a Claude prompt in this worktree |
| `C` | Open Claude interactively (resumes the last run's session) |
| `x` | Stop the running Claude run / dismiss a finished one |
| **Review** | |
| `R` | Review changes (see below) |
| `m` | Merge into another worktree |
| `M` | Clean up merged worktrees (and their branches) |
| `a` | Apply the state the PR suggests |
| **View** | |
| `/` | Filter (Enter keeps it, Esc clears it) |
| `Esc` | Clear filter |
| `S` | Cycle sort order (smart → recent → name → state) |
| `H` | Show / hide `done` worktrees |
| `r` / `F5` | Refresh |
| **General** | |
| `?` | Help |
| `q` / `Ctrl-c` | Quit |

In forms: `Tab` / `Shift-Tab` (or `↓` / `↑`) move between fields, `Enter`
submits, `Esc` cancels; on the edit form's state field `←` / `→` (or `Space`)
change the state. In the new-worktree form, `Ctrl-n` / `Ctrl-p` pick from
matching existing branches and `Tab` accepts a suggestion. In the state
picker, `j` / `k` move, `Enter` applies and `1`–`6` pick a state directly.
In the switch-branch form, typing filters existing branches, `Ctrl-n` /
`Ctrl-p` (or `↓` / `↑`) highlight one, `Tab` copies it into the input and
`Enter` checks out the highlighted branch — else the typed one: a local
branch, else a new branch tracking the remote branch of that name, else a
new branch at `HEAD`. Branches checked out in another worktree cannot be
chosen. In the remove dialog, `f` toggles force, `b` also deletes the branch, and
`y` / `Enter` confirm. In the Claude prompt, `Enter` runs and `Esc`
cancels; after an earlier run, `Tab` moves to the session choice, where
`←` / `→` (or `Space`) switch between a new session and continuing the
last one. In the merge dialog, `j` / `k` (or `1`–`9`) pick the target,
`s` cycles the merge style and `Enter` merges. In the review view, `j` /
`k` select a file or entity in the change summary and show its line diff,
`Esc` shows the whole line diff again; `Space` / `PgDn`, `PgUp`, `g` / `G`
scroll the line diff; `{` / `}` select the previous / next changed entity
(function, type, section); a click selects a row and the mouse wheel
scrolls the pane under the pointer (while the review is open `wt` captures
the mouse; hold Shift — Option in iTerm2 — to select text); `n` / `p` (or
`Tab`) move through the queue; `a` accepts, `m` merges into a chosen worktree, `c` follows up,
`C` opens the session, `o` opens the editor, `x` dismisses, `d` discards,
`r` reloads and `Esc` closes (once nothing is selected).

## CLI

Every subcommand accepts the global options `-C <dir>` (run as if started in
`<dir>`), `--cd-file <file>` and `--config <file>`. A *query* is matched, in
order, against the worktree's key (admin directory name, `(main)` for the
main worktree), branch, directory name and path; failing that, it is
fuzzy-matched against directory name and branch, and only then against the
purpose as well.

| Command | Description |
|---|---|
| `wt` | Open the TUI. |
| `wt list [--json] [--state <s>] [--prs]` (alias `ls`) | Table of worktrees: state, name, purpose, changes (`+staged ~modified ?untracked !conflicted`), ahead/behind (`↑1 ↓2`, `=` in sync), path. `--json` emits a stable machine-readable array. `--prs` also fetches pull requests with `gh` (adds `pr` to the JSON). |
| `wt new <branch> [--base <ref>] [--purpose <text>] [--state <s>] [--tag <t>]… [--path <p>] [--link <url>]` | Check out `<branch>` in a new worktree (created from `--base` / the default base if it does not exist yet), record its metadata and print the path. |
| `wt go <query>` | `cd` into a worktree (prints the path without shell integration). |
| `wt path <query>` | Print a worktree's path, e.g. `code "$(wt path login)"`. |
| `wt set [<query>] [--purpose …] [--state …] [--tag <t>]… [--clear-tags] [--link …] [--clear-link] [--pin \| --unpin] [--notes <text>\|-]` | Update metadata; defaults to the worktree you are in. `--notes -` reads stdin. |
| `wt show [<query>]` | Details: purpose, state, tags, link, status, recent commits, the latest Claude run, notes. |
| `wt diff [<query>] [--base <ref>] [--json]` | Which functions, types and sections a worktree changed since its base (committed, uncommitted and untracked), cosmetic edits marked. `--json` for scripts and agents. |
| `wt rm <query> [--force] [--delete-branch]` (alias `remove`) | Remove a worktree and its metadata (never the main worktree). |
| `wt prune` | `git worktree prune`, then drop metadata of worktrees that no longer exist. |
| `wt merge [<query>] [--into <query>] [--style merge\|ff\|squash] [--commit] [-m/--message <msg>]` | Merge a worktree's branch (default: the current one) into another worktree (default: the one with the base branch, else the main worktree). `--commit` commits uncommitted changes first. Marks the worktree `done`. |
| `wt push [<query>]` | Push a worktree's branch (default: the current one): publishes it when the remote does not have it yet, pushes to the fork it tracks, forces with a lease after a rebase. Never commits or opens a pull request. |
| `wt clean [-n/--dry-run]` | Remove merged worktrees with their branches: PR merged on GitHub, or merged by `wt merge` — and unchanged since. |
| `wt init <zsh\|bash\|fish>` | Print the shell integration. |
| `wt completions <shell>` | Print shell completions. |
| `wt config [--path \| --default]` | Show the effective configuration, its file path, or a commented default file. |

States accept unique prefixes: `wt set --state rev`.

## Configuration

`wt` reads `$WT_CONFIG` if set, else `config.toml` in the platform config
directory (`~/.config/wt/` on Linux, `~/Library/Application Support/wt/` on
macOS); `wt config --path` prints the location. Start from the defaults with:

```sh
mkdir -p "$(dirname "$(wt config --path)")"
wt config --default > "$(wt config --path)"
```

| Key | Default | Meaning |
|---|---|---|
| `worktree_path` | `"{repo_parent}/{repo}.worktrees/{branch}"` | Template for new worktree paths. Placeholders: `{repo}`, `{repo_parent}`, `{repo_root}`, `{branch}` (sanitized: `feat/x` → `feat-x`), `{home}`; `~/` and `$VARS` expand; relative results are resolved against the repo root. |
| `default_base` | `""` | Start point for new branches. Empty: `origin/HEAD`, else the first of `main`, `master`, `trunk`, `develop`. |
| `editor` | `""` | Editor command (may include arguments; `{path}` marks where the path goes, else it is appended). Empty: `$VISUAL`, `$EDITOR`, `vi`. |
| `editor_in_terminal` | `true` | Suspend the TUI while the editor runs. Set `false` for GUI editors (`code`, `zed`). |
| `shell` | `""` | Shell for "open shell here". Empty: `$SHELL`, then `/bin/sh`. |
| `refresh_interval_secs` | `30` | Automatic status refresh interval; `0` disables (focus changes and `r` still refresh). |
| `hide_done` | `false` | Hide `done` worktrees at startup. |
| `recent_commits` | `10` | Commits shown in the detail pane. |
| `claude_command` | `"claude --permission-mode auto"` | Claude Code command for `c` / `C`, may include arguments. `wt` appends `-p --output-format stream-json --verbose` for headless runs. |
| `github_refresh_secs` | `120` | Seconds between PR/CI refreshes through `gh`; `0` disables. Off automatically without `gh`, a remote or a login. |
| `merge_style` | `"merge"` | Local merges (`m`, `wt merge`, review accept without a remote): `"merge"` (always a merge commit), `"ff"` (fast-forward only) or `"squash"`. |
| `theme` | `"auto"` | TUI colours: `"auto"` (Catppuccin Mocha or Latte in truecolor terminals, picked from the terminal's background; the terminal's ANSI colours elsewhere), `"dark"`, `"light"` or `"ansi"`. `NO_COLOR` turns colours off. |
| `notify_command` | `""` | Shell command run when a headless Claude run ends — even after `wt` has exited. `$WT_WORKTREE` and `$WT_EXIT_CODE` are set. |
| `commit_instructions` | `""` | Style instructions for the commit messages `wt` writes (review accept, merging uncommitted changes). When set, Claude (`claude_command`) writes each message from the staged diff, with these instructions in its system prompt. Empty: the worktree's purpose. See [Messages in your style](#messages-in-your-style). |
| `pr_instructions` | `""` | Style instructions for the pull requests `wt` opens. When set, Claude writes the title and description from the branch's commits and diff. Empty: the purpose as title, the Claude prompt and summary as description. |

Unknown keys are rejected so typos surface immediately.

## Claude Code runs

`c` asks for a prompt and starts `claude -p` in the selected worktree. The
prompt goes in on stdin and the output is `--output-format stream-json`.
The run is **detached**: it has its own process group and writes to files,
so you can keep using `wt`, `cd` into another worktree with Enter, or quit.
`wt` shows the run again the next time it starts. One run per worktree at
a time; a new prompt replaces the record of the previous, finished run.

- **List**: a spinner while Claude works, then `✻` in green (done), red
  (failed or interrupted) or yellow (stopped). The header counts active runs.
- **Detail pane**: state, elapsed time, turns and cost, the prompt, and
  either Claude's latest action (`Edit src/main.rs`, `Bash cargo test`) or
  its final answer. A toast appears when a run finishes.
- **Continue**: `C` opens Claude interactively on the run's session
  (`claude --resume <id>`), with `wt` suspended. For a quick follow-up
  without leaving `wt`, press `c` and pick *continue the last run's
  session*. Without a `wt` run, `c` instead offers *continue the latest
  session here* (`claude --continue`) when Claude Code has a session saved
  for the worktree (under `$CLAUDE_CONFIG_DIR`, default `~/.claude`), e.g.
  one you started yourself in a terminal there.
- **Stop / dismiss**: `x` sends SIGTERM to a running Claude and everything
  it started (after confirmation). On a finished run, `x` deletes the
  record. Removing a worktree stops its run.
- **Permissions**: a headless run cannot ask you anything, so tool calls
  that would need a prompt are refused. The default `claude_command` uses
  auto mode (`--permission-mode auto`), which approves or refuses each such
  call on its own. Choose another mode in the config, e.g.
  `claude_command = "claude --permission-mode acceptEdits"` to allow only
  file edits. Refused calls show up in the detail pane.
- `wt show` prints the latest run, and `wt list --json` includes it as
  `claude`.

Runs live next to the metadata in `$GIT_COMMON_DIR/wt/runs/` (`main/`, or
`linked/<admin name>/` for a linked worktree): `run.json`, `prompt.txt`,
`stream.jsonl` (Claude's full output), `stderr.log` and the recorded exit
status. `wt prune` drops runs of worktrees that no longer exist.

## Reviewing, merging and pull requests

**Review view.** `R` opens the review view on the selected worktree, with or
without a Claude run: on one side its purpose, Claude's prompt and summary
(when there is a run), the commits and the change summary (every changed
file, untracked ones included, with its changed entities); on the other the
line diff against the merge base with the base branch (`default_base`) —
committed, uncommitted and untracked work together — or the part of it the
selected file or entity covers. For an entity, the lines inside it are marked
with a bar and the rest of its hunks muted, and the pane scrolls to it.

**Review queue.** `n` / `p` step through the review queue: first every
worktree whose Claude run has finished, oldest first, then every worktree
with changes against the base branch (uncommitted or untracked files, or
commits the base branch does not have), in list order. Worktrees where Claude
is still working are left out. For each entry:

- `a` **accept**. With a remote: commit any uncommitted changes, push the
  branch and open a pull request (or reuse the open one); the PR link is
  stored and the worktree moves to `review`. The branch is pushed with
  `git push --set-upstream <remote> <branch>`, so one the remote does not
  have yet is published — including one that merely tracks the branch it
  was started from, such as `origin/main`. A branch that tracks a branch of
  the same name on another remote (a fork) is pushed there. After a rebase
  the push is retried with `--force-with-lease --force-if-includes`, which
  still refuses to drop commits someone else pushed; the toast says so. Without a remote: merge it
  locally (below). Both ask for confirmation first.
- `c` **follow up**: a new prompt that continues the run's session (a fresh
  one without a run).
- `x` **dismiss**: drop the run record (nothing in the worktree changes);
  only with a run.
- `d` **discard**: remove the worktree.

Accepting, following up or dismissing moves on to the next entry.

**Local merges.** `m` (or `wt merge`) merges a worktree's branch into the
branch checked out in another worktree, by running git in that worktree. The
target defaults to the worktree that has the base branch checked out, else
the main worktree. The target must have no uncommitted changes; uncommitted
changes in the source are committed first (the TUI shows them in the dialog,
the CLI needs `--commit`). A merge that conflicts is rolled back
(`git reset --merge`) and the conflicting files are reported, so the target
is always left as it was. The merged worktree becomes `done` and remembers
what was merged.

**Pull requests.** With the [GitHub CLI](https://cli.github.com) installed
and logged in, `wt` fetches the repository's recent PRs (one `gh pr list`
call every `github_refresh_secs`, and on `r`). A worktree's PR is the one
whose head is its branch (forks are ignored). The list shows `#12✓` (green
open, grey draft, magenta merged, red closed; `✓` checks passed, `●`
running, `✗` failed), the detail pane the review decision and checks, and
`u` opens the PR when no link is set. When the PR suggests another state —
merged → `done`; changes requested or failing checks → `active`; open →
`review` — the detail pane says so and `a` applies it. Deliberate states
(`blocked`, `planned`, `paused`) are never overridden for open PRs.

**Cleanup.** `M` (or `wt clean`) removes worktrees whose work has landed —
PR merged, or merged with `wt merge` — and force-deletes their branches
(needed after squash merges). It only does so while the branch still points
at the commit that was merged and the worktree has no uncommitted or
untracked files; everything else is listed as kept, with the reason.

**Push, pull and rebase.** `O` pushes the selected worktree's branch the
same way accepting a review does (publishing it, pushing to the fork it
tracks, forcing with a lease after a rebase) — without committing anything
or opening a pull request. `U` runs `git pull` in the selected worktree
(honouring your `pull.rebase` setting); `B` rebases its branch onto the
base branch, fetching it first when it is a remote branch such as
`origin/main`. Both refuse to start while a merge or rebase is in progress
or files are conflicted, the rebase also with uncommitted changes. If
either stops on conflicts it is aborted and the conflicting files are
reported, so the worktree is exactly as it was. While a push, pull, rebase or
branch switch runs, no other git action starts, and Claude, merges, publishing and
removal wait for that worktree.

### Messages in your style

With `commit_instructions` or `pr_instructions` set, the commit messages
and pull requests `wt` creates are written by Claude: `wt` runs
`claude_command` with `-p --output-format text --tools "" --strict-mcp-config
--no-session-persistence --system-prompt <prompt>`, where the system prompt
asks for a commit message (or a PR title and Markdown description) and ends
with your instructions. Claude only writes text here — no tools, no MCP
servers — and is stopped after two minutes. The diff (staged changes, or the
branch's commits and diff against the remote base branch) and `wt`'s own
text (purpose, Claude prompt and summary) go in on stdin. For example:

```toml
commit_instructions = "Conventional commits (feat:, fix:, …), imperative mood, subject under 60 characters, a body explaining why."
pr_instructions = """
Title in sentence case. Description with ## Summary, ## Why and ## Testing sections.
"""
```

If Claude cannot be run, times out or replies with nothing, `wt` uses its own text
and says so in the toast (or as a note from `wt merge`). An explicit
`wt merge -m` message is always used as given. The publish and merge
dialogs say when Claude will write the message.

**Notifications.** Set `notify_command` to hear about finished runs even
after quitting `wt`, e.g. on macOS
`osascript -e 'display notification "Claude finished" with title "wt"'` or
on Linux `notify-send wt "Claude finished in $WT_WORKTREE"`.

## Where metadata lives

Metadata is stored per repository in **`$GIT_COMMON_DIR/wt/meta.toml`**
(usually `<main worktree>/.git/wt/meta.toml`):

- it is **shared by every worktree** of the repository — all worktrees have
  the same common git directory;
- it is **never committed** and needs no `.gitignore` entry, because it lives
  inside `.git`;
- it **disappears with the repository**, so nothing is left behind;
- worktrees are keyed by git's **administrative name**
  (`.git/worktrees/<name>`), which survives `git worktree move`, unlike paths
  or branch names.

The file is plain, human-editable TOML and is written atomically (temp file +
rename). `wt prune` drops entries for worktrees that no longer exist.

## Design

```
 main.rs / cli.rs           entry points (TUI + scriptable subcommands)
 runtime.rs / worker.rs     event loop, terminal, background git jobs   (I/O)
 ui/*                       pure rendering of `App` into a ratatui Frame
 app/*                      pure state machine: keys/messages -> state + effects
 workspace.rs               blocking façade combining repo + config + metadata
 claude.rs                  detached headless Claude Code runs per worktree
 compose.rs                 commit messages / PRs written by Claude in your style
 sync.rs                    push, pull, rebase and branch switches per worktree
 semantic.rs                entity-level change summaries (sem-core)
 git/*, meta/*, config.rs   git plumbing, metadata store, configuration
 model.rs, error.rs, fuzzy.rs, timefmt.rs, shell.rs   leaf utilities
```

- **Elm-style core.** `App` is plain data plus pure transitions:
  `handle_key`, `handle_paste` and `handle_msg` update state and return a list
  of `Effect`s; they never perform I/O or read the clock. The whole
  interaction model is unit-tested without a terminal or a repository.
- **Effects at the edge.** The runtime executes effects: git work runs on a
  rayon pool (one job per worktree for status, so one slow checkout never
  blocks the rest) and reports back as `Msg`s over a channel; terminal-bound
  effects (editor, shell, clipboard) and metadata saves run on the main
  thread, suspending and restoring the terminal around child processes.
- **Rendering** is a pure function of `&App` with ratatui; the terminal is
  restored on exit and on panic.
- **Git via the CLI.** `wt` drives the `git` executable (porcelain `-z`
  output, `GIT_OPTIONAL_LOCKS=0` so background refreshes never contend with
  your own git commands) rather than a library, so worktree semantics match
  `git worktree` exactly.
- **Crates over custom code**: ratatui + crossterm (terminal), tui-input
  (text fields), nucleo-matcher (fuzzy matching), jiff (time), clap +
  clap_complete (CLI), serde/toml/serde_json, tempfile (atomic writes),
  open (URLs), directories, shell-words / shellexpand / path-clean,
  sem-core (entity-level diffs; file contents still come from the git CLI),
  wait-timeout (bounded Claude calls).

## Development

```sh
cargo test                      # unit + CLI integration tests (needs git)
cargo clippy --all-targets      # pedantic lints are enabled in Cargo.toml
```

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or <https://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or <https://opensource.org/licenses/MIT>)

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.

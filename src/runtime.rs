//! The interactive event loop: owns the terminal, feeds input and worker
//! results into the pure [`App`], and executes the [`Effect`]s it returns.

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use crossterm::clipboard::CopyToClipboard;
use crossterm::event::{self, Event, KeyEventKind};
use crossterm::execute;

use crate::app::{App, AppInit, Effect, Msg};
use crate::claude;
use crate::config::{Config, ThemeChoice};
use crate::timefmt;
use crate::tui::Tui;
use crate::ui::{self, Theme, UiState};
use crate::worker::Worker;
use crate::workspace::Workspace;

/// Interval between [`Msg::Tick`]s.
const TICK: Duration = Duration::from_millis(250);
/// Upper bound on how long we block waiting for input, so that worker
/// results are picked up promptly even between ticks.
const MAX_POLL: Duration = Duration::from_millis(40);

/// Options for [`run`].
#[derive(Debug, Clone)]
pub struct RunOptions {
    /// Any directory inside the repository to manage.
    pub start_dir: PathBuf,
    /// Effective configuration.
    pub config: Config,
}

/// The theme for this terminal; asks it for its background colour (before
/// raw mode is entered) only when that decides the theme.
fn detect_theme(choice: ThemeChoice) -> Theme {
    let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
    let truecolor = std::env::var("COLORTERM").is_ok_and(|v| v == "truecolor" || v == "24bit");
    Theme::resolve(choice, no_color, truecolor, || {
        terminal_colorsaurus::theme_mode(terminal_colorsaurus::QueryOptions::default())
            .ok()
            .map(|mode| mode == terminal_colorsaurus::ThemeMode::Dark)
    })
}

/// Run the TUI until the user quits. Returns the worktree path chosen with
/// Enter, if any.
pub fn run(options: RunOptions) -> anyhow::Result<Option<PathBuf>> {
    let RunOptions { start_dir, config } = options;
    let workspace = Workspace::open(&start_dir, config)?;
    let meta = workspace.load_meta()?;
    // Two git probes before the first frame: run them side by side.
    let (default_base, has_remote) = rayon::join(
        || workspace.default_base(),
        || crate::review::has_remote(&workspace.repo),
    );
    let app = App::new(AppInit {
        repo_name: workspace.repo.name.clone(),
        path_ctx: workspace.path_context(),
        config: workspace.config.clone(),
        default_base,
        meta,
        now: timefmt::now(),
        has_remote,
    });

    let (tx, rx) = mpsc::channel();
    let worker = Worker::new(
        workspace.repo.clone(),
        &workspace.config,
        app.default_base.as_deref(),
        tx,
    );
    ui::set_theme(detect_theme(workspace.config.theme));
    let tui = Tui::new().context("failed to initialise the terminal")?;
    let mut runtime = Runtime {
        app,
        tui,
        worker,
        rx,
        workspace,
        ui: UiState::default(),
    };
    runtime.event_loop()?;
    Ok(runtime.app.exit_path.take())
}

struct Runtime {
    app: App,
    tui: Tui,
    worker: Worker,
    rx: Receiver<Msg>,
    workspace: Workspace,
    ui: UiState,
}

impl Runtime {
    fn event_loop(&mut self) -> anyhow::Result<()> {
        let startup = self.app.startup_effects();
        self.run_effects(startup)?;
        let mut last_tick = Instant::now();
        let mut dirty = true;

        while !self.app.should_quit {
            if dirty {
                self.draw()?;
                dirty = false;
            }
            let timeout = TICK.saturating_sub(last_tick.elapsed()).min(MAX_POLL);
            if event::poll(timeout)? {
                dirty |= self.handle_event(event::read()?)?;
                // Drain whatever else is queued so typing never lags behind.
                while !self.app.should_quit && event::poll(Duration::ZERO)? {
                    dirty |= self.handle_event(event::read()?)?;
                }
            }
            while let Ok(msg) = self.rx.try_recv() {
                self.feed(msg)?;
                dirty = true;
            }
            if last_tick.elapsed() >= TICK {
                last_tick = Instant::now();
                self.feed(Msg::Tick {
                    now: timefmt::now(),
                })?;
                dirty = true;
            }
        }
        Ok(())
    }

    fn draw(&mut self) -> io::Result<()> {
        let Self { app, tui, ui, .. } = self;
        tui.set_mouse(app.wants_mouse())?;
        tui.terminal().draw(|frame| ui::draw(frame, app, ui))?;
        Ok(())
    }

    /// Apply one terminal event. Returns whether a redraw is needed.
    fn handle_event(&mut self, event: Event) -> anyhow::Result<bool> {
        let effects = match event {
            Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                self.app.handle_key(key)
            }
            Event::Paste(text) => self.app.handle_paste(&text),
            Event::Mouse(mouse) if self.app.wants_mouse() => {
                let effects = match self.ui.review.mouse(mouse) {
                    Some(action) => self.app.handle_mouse(action),
                    None => Vec::new(),
                };
                self.run_effects(effects)?;
                return Ok(true);
            }
            Event::FocusGained => self.app.handle_msg(Msg::FocusGained),
            Event::Resize(..) => Vec::new(),
            _ => return Ok(false),
        };
        self.run_effects(effects)?;
        Ok(true)
    }

    fn feed(&mut self, msg: Msg) -> anyhow::Result<()> {
        let effects = self.app.handle_msg(msg);
        self.run_effects(effects)
    }

    /// Execute effects until none remain: synchronous effects produce
    /// messages whose handling may in turn produce more effects.
    fn run_effects(&mut self, effects: Vec<Effect>) -> anyhow::Result<()> {
        let mut queue = VecDeque::from(effects);
        while let Some(effect) = queue.pop_front() {
            if effect == Effect::ListWorktrees {
                // Pick up metadata edited outside the TUI before the next save.
                let meta = self.workspace.load_meta().map_err(|e| e.to_string());
                queue.extend(self.app.handle_msg(Msg::Meta(meta)));
            }
            let Some(local) = self.worker.spawn(effect) else {
                continue;
            };
            if let Some(msg) = self.execute_local(local)? {
                queue.extend(self.app.handle_msg(msg));
            }
        }
        Ok(())
    }

    /// Effects that need the main thread (terminal, disk, clipboard).
    /// Only terminal failures are fatal; everything else becomes a message.
    fn execute_local(&mut self, effect: Effect) -> anyhow::Result<Option<Msg>> {
        let msg = match effect {
            Effect::SaveMeta(meta) => {
                self.workspace
                    .save_meta(&meta)
                    .err()
                    .map(|e| Msg::OpResult {
                        label: "save metadata".into(),
                        result: Err(e.to_string()),
                        refresh: false,
                    })
            }
            // Success needs no message: the user sees the editor.
            Effect::OpenEditor(path) => self
                .open_editor(&path)?
                .err()
                .map(|e| op_result("editor", Err(e), false)),
            Effect::OpenShell(path) => Some(op_result("shell", self.open_shell(&path)?, true)),
            Effect::OpenClaude { path, session } => Some(op_result(
                "claude",
                self.open_claude(&path, session.as_deref())?,
                true,
            )),
            Effect::EditNotes { key, initial } => Some(Msg::NotesEdited {
                key,
                result: self.edit_notes(&initial)?,
            }),
            Effect::OpenUrl(url) => open::that_detached(&url)
                .err()
                .map(|e| op_result("open link", Err(format!("cannot open {url}: {e}")), false)),
            Effect::CopyToClipboard(text) => {
                execute!(io::stdout(), CopyToClipboard::to_clipboard_from(text))
                    .err()
                    .map(|e| op_result("copy", Err(e.to_string()), false))
            }
            // Background effects never reach this point (see Worker::spawn).
            Effect::ListWorktrees
            | Effect::LoadSnapshots(_)
            | Effect::LoadBranches
            | Effect::Create { .. }
            | Effect::Remove { .. }
            | Effect::Prune
            | Effect::SetLock { .. }
            | Effect::LoadClaude(_)
            | Effect::FindClaudeSession { .. }
            | Effect::StartClaude { .. }
            | Effect::StopClaude { .. }
            | Effect::DismissClaude { .. }
            | Effect::LoadPrs
            | Effect::LoadDiff { .. }
            | Effect::Merge { .. }
            | Effect::Publish { .. }
            | Effect::Sync { .. }
            | Effect::CleanMerged(_) => None,
        };
        Ok(msg)
    }

    /// Open the configured editor in `dir`. The outer `Result` is a terminal
    /// failure; the inner one is the editor's outcome.
    fn open_editor(&mut self, dir: &Path) -> io::Result<Result<(), String>> {
        let argv = self.app.config.editor_command(dir);
        if self.app.config.editor_in_terminal {
            self.tui.run_suspended(|| run_foreground(&argv, Some(dir)))
        } else {
            Ok(spawn_detached(&argv, dir))
        }
    }

    fn open_shell(&mut self, dir: &Path) -> io::Result<Result<(), String>> {
        let shell = self.app.config.shell_program();
        self.run_interactive(&[shell], dir)
    }

    /// Interactive Claude Code in `dir` (resuming `session`), TUI suspended.
    fn open_claude(&mut self, dir: &Path, session: Option<&str>) -> io::Result<Result<(), String>> {
        let resume = session.map(|id| claude::Resume::Id(id.to_owned()));
        let argv = claude::interactive_argv(&self.app.config.claude_argv(), resume.as_ref());
        self.run_interactive(&argv, dir)
    }

    /// Run an interactive program (shell, Claude) in `dir` with the TUI
    /// suspended. Its exit status reflects whatever the user did last, so
    /// only a failure to start it counts as an error.
    fn run_interactive(&mut self, argv: &[String], dir: &Path) -> io::Result<Result<(), String>> {
        self.tui.run_suspended(|| {
            let (program, rest) = argv.split_first().ok_or("nothing to run")?;
            Command::new(program)
                .args(rest)
                .current_dir(dir)
                .status()
                .map(drop)
                .map_err(|e| format!("cannot start {program}: {e}"))
        })
    }

    fn edit_notes(&mut self, initial: &str) -> io::Result<Result<String, String>> {
        let file = match notes_file(initial) {
            Ok(f) => f,
            Err(e) => return Ok(Err(format!("cannot create temp file: {e}"))),
        };
        let argv = self.app.config.editor_command(file.path());
        let dir = file.path().parent().map(Path::to_path_buf);
        let outcome = self
            .tui
            .run_suspended(|| run_foreground(&argv, dir.as_deref()))?;
        Ok(outcome.and_then(|()| {
            // Read by path: editors often replace the file instead of writing in place.
            fs::read_to_string(file.path()).map_err(|e| format!("cannot read notes back: {e}"))
        }))
    }
}

fn op_result(label: &str, result: Result<(), String>, refresh: bool) -> Msg {
    Msg::OpResult {
        label: label.into(),
        result,
        refresh,
    }
}

/// Create a `.md` temp file pre-filled with `initial`.
fn notes_file(initial: &str) -> io::Result<tempfile::NamedTempFile> {
    let mut file = tempfile::Builder::new()
        .prefix("wt-notes-")
        .suffix(".md")
        .tempfile()?;
    io::Write::write_all(&mut file, initial.as_bytes())?;
    file.as_file().sync_all()?;
    Ok(file)
}

/// Run `argv` attached to the terminal and wait; non-zero exit is an error.
pub fn run_foreground(argv: &[String], dir: Option<&Path>) -> Result<(), String> {
    let (program, rest) = argv.split_first().ok_or("no editor configured")?;
    let mut cmd = Command::new(program);
    cmd.args(rest);
    if let Some(dir) = dir {
        cmd.current_dir(dir);
    }
    let status = cmd
        .status()
        .map_err(|e| format!("cannot start {program}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{program} exited with {status}"))
    }
}

/// Start `argv` in the background, detached from the terminal.
pub fn spawn_detached(argv: &[String], dir: &Path) -> Result<(), String> {
    let (program, rest) = argv.split_first().ok_or("no editor configured")?;
    Command::new(program)
        .args(rest)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
        .map_err(|e| format!("cannot start {program}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn foreground_reports_exit_status() {
        assert_eq!(run_foreground(&argv(&["true"]), None), Ok(()));
        let err = run_foreground(&argv(&["false"]), None).unwrap_err();
        assert!(err.contains("false exited"), "{err}");
        assert!(run_foreground(&[], None).is_err());
        let err = run_foreground(&argv(&["/nonexistent/wt-editor"]), None).unwrap_err();
        assert!(err.contains("cannot start"), "{err}");
    }

    #[test]
    fn foreground_uses_dir() {
        let dir = tempfile::tempdir().unwrap();
        run_foreground(&argv(&["sh", "-c", "echo hi > out.txt"]), Some(dir.path())).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("out.txt")).unwrap(),
            "hi\n"
        );
    }

    #[test]
    fn detached_spawn() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(spawn_detached(&argv(&["true"]), dir.path()), Ok(()));
        assert!(spawn_detached(&argv(&["/nonexistent/wt-editor"]), dir.path()).is_err());
    }

    #[test]
    fn notes_file_roundtrip_through_editor() {
        let file = notes_file("hello").unwrap();
        assert!(file.path().extension().is_some_and(|e| e == "md"));
        assert_eq!(fs::read_to_string(file.path()).unwrap(), "hello");
        // Simulate an editor that appends a line.
        let path = file.path().display().to_string();
        run_foreground(
            &argv(&["sh", "-c", "printf ' world' >> \"$1\"", "sh", &path]),
            None,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(file.path()).unwrap(), "hello world");
    }
}

//! Headless end-to-end test of the interactive TUI.
//!
//! Builds an [`App`] exactly like the runtime does, executes its effects
//! synchronously with the real worker jobs against a throwaway repository,
//! drives it with key events, and renders every step with ratatui's
//! `TestBackend` at a wide (120×40) and a narrow (60×20) size.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use wt::app::{App, AppInit, ConfirmKind, Effect, Mode, Msg};
use wt::claude::{RunState, StartRequest};
use wt::config::Config;
use wt::meta::WorkState;
use wt::model::{Load, WorktreeKey};
use wt::ui::{self, UiState};
use wt::worker;
use wt::workspace::Workspace;

const SIZES: [(u16, u16); 2] = [(120, 40), (60, 20)];
const NOW: i64 = 1_800_000_000;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The runtime's event loop without a terminal: effects are executed
/// synchronously (background jobs via the same `worker` functions the
/// runtime uses) and every resulting message is fed back into the app.
struct Harness {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    workspace: Workspace,
    app: App,
    /// Terminal-bound effects the runtime would run on the main thread.
    local: Vec<Effect>,
    ui: [UiState; 2],
}

impl Harness {
    fn new() -> Self {
        Self::with_config(Config::default())
    }

    fn with_config(config: Config) -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = std::fs::canonicalize(tmp.path()).unwrap().join("proj");
        std::fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q"]);
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "first commit"]);
        std::fs::write(root.join("b.txt"), "b\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "second commit"]);

        let workspace = Workspace::open(&root, config).expect("open workspace");
        let app = App::new(AppInit {
            repo_name: workspace.repo.name.clone(),
            path_ctx: workspace.path_context(),
            config: workspace.config.clone(),
            default_base: workspace.default_base(),
            meta: workspace.load_meta().unwrap(),
            now: NOW,
            has_remote: false,
        });
        let mut h = Self {
            _tmp: tmp,
            root,
            workspace,
            app,
            local: Vec::new(),
            ui: [UiState::default(), UiState::default()],
        };
        let startup = h.app.startup_effects();
        h.run(startup);
        h
    }

    fn run(&mut self, effects: Vec<Effect>) {
        let base = self.app.default_base.clone();
        let mut queue = VecDeque::from(effects);
        while let Some(effect) = queue.pop_front() {
            let repo = &self.workspace.repo;
            let msgs = match effect {
                // Like the runtime: re-read metadata alongside every re-list.
                Effect::ListWorktrees => vec![
                    Msg::Meta(self.workspace.load_meta().map_err(|e| e.to_string())),
                    worker::list_worktrees(repo),
                ],
                Effect::LoadSnapshots(targets) => targets
                    .into_iter()
                    .map(|(key, path)| worker::load_snapshot(repo, key, path, 10, base.as_deref()))
                    .collect(),
                Effect::LoadBranches => vec![worker::load_branches(repo)],
                Effect::Create { req, meta } => vec![worker::create(repo, &req, meta)],
                Effect::Remove {
                    key,
                    name,
                    path,
                    force,
                    delete_branch,
                } => vec![worker::remove(
                    repo,
                    key,
                    name,
                    &path,
                    force,
                    delete_branch.as_deref(),
                )],
                Effect::Prune => vec![worker::prune(repo)],
                Effect::SetLock { path, lock } => {
                    vec![worker::set_lock(repo, &path, lock.as_deref())]
                }
                Effect::SaveMeta(meta) => {
                    self.workspace.save_meta(&meta).expect("save meta");
                    Vec::new()
                }
                Effect::LoadClaude(targets) => targets
                    .into_iter()
                    .map(|(key, epoch)| worker::load_claude(repo, key, epoch))
                    .collect(),
                // The real lookup would read the developer's ~/.claude.
                Effect::FindClaudeSession { key, .. } => {
                    vec![Msg::ClaudeSession { key, found: false }]
                }
                // Synchronous like everything here: wait for the (fake)
                // claude to exit, then report it like the runtime's waiter.
                Effect::StartClaude {
                    key,
                    path,
                    prompt,
                    resume,
                } => {
                    let command = self.workspace.config.claude_argv();
                    let req = StartRequest {
                        worktree: &path,
                        prompt: &prompt,
                        resume: resume.as_ref(),
                        command: &command,
                        notify: None,
                        now: wt::timefmt::now(),
                    };
                    let (tx, rx) = mpsc::channel();
                    let mut msgs = vec![worker::start_claude(repo, key, &req, tx)];
                    // `Msg::ClaudeExited` once it ends; nothing if the start
                    // failed (the sender is dropped).
                    msgs.extend(rx.recv().ok());
                    msgs
                }
                Effect::StopClaude { key, epoch } => vec![worker::stop_claude(repo, key, epoch)],
                Effect::DismissClaude { key, epoch } => {
                    vec![worker::dismiss_claude(repo, key, epoch)]
                }
                Effect::Sync { key, path, op } => vec![worker::sync(repo, key, &path, op)],
                other => {
                    self.local.push(other);
                    Vec::new()
                }
            };
            for msg in msgs {
                queue.extend(self.app.handle_msg(msg));
            }
        }
    }

    fn key(&mut self, code: KeyCode) {
        self.key_with(code, KeyModifiers::NONE);
    }

    fn key_with(&mut self, code: KeyCode, mods: KeyModifiers) {
        let effects = self.app.handle_key(KeyEvent::new(code, mods));
        self.run(effects);
    }

    fn chars(&mut self, s: &str) {
        for c in s.chars() {
            self.key(KeyCode::Char(c));
        }
    }

    /// Render at both sizes; return the wide and narrow screens as text.
    fn render(&mut self) -> [String; 2] {
        let mut out = [String::new(), String::new()];
        for (i, (w, h)) in SIZES.into_iter().enumerate() {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal
                .draw(|f| ui::draw(f, &self.app, &mut self.ui[i]))
                .unwrap();
            out[i] = text(terminal.backend().buffer());
        }
        out
    }

    fn selected_name(&self) -> Option<String> {
        self.app.selected().map(wt::model::Worktree::display_name)
    }

    fn worktree_names(&self) -> Vec<String> {
        self.app
            .worktrees
            .iter()
            .map(wt::model::Worktree::display_name)
            .collect()
    }

    fn key_of(&self, branch: &str) -> WorktreeKey {
        let found = self
            .app
            .worktrees
            .iter()
            .find(|w| w.info.branch.as_deref() == Some(branch));
        let Some(wt) = found else {
            panic!("no worktree for {branch}")
        };
        wt.info.key.clone()
    }
}

fn text(buf: &Buffer) -> String {
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

fn assert_contains(screen: &str, needle: &str) {
    assert!(
        screen.contains(needle),
        "expected {needle:?} on screen:\n{screen}"
    );
}

#[test]
#[allow(clippy::too_many_lines, reason = "one linear end-to-end scenario")]
fn tui_end_to_end_headless() {
    let mut h = Harness::new();

    // Startup: list + snapshots + branches loaded.
    assert!(!h.app.loading);
    assert_eq!(h.worktree_names(), ["main"]);
    assert!(matches!(h.app.worktrees[0].snapshot, Load::Ready(_)));
    let [wide, narrow] = h.render();
    assert_contains(&wide, "proj");
    assert_contains(&wide, "main");
    assert_contains(&wide, "second commit");
    assert_contains(&narrow, "main");

    // Help overlay, scrolled, then closed by any other key.
    h.key(KeyCode::Char('?'));
    assert!(matches!(h.app.mode, Mode::Help { .. }));
    let [wide, _] = h.render();
    assert_contains(&wide, "New worktree");
    h.key(KeyCode::Char('j'));
    h.render();
    h.key(KeyCode::Esc);
    assert!(matches!(h.app.mode, Mode::Normal));

    // New-worktree form: branch, (default base), purpose → Create.
    h.key(KeyCode::Char('n'));
    assert!(matches!(h.app.mode, Mode::NewWorktree(_)));
    h.render();
    h.chars("feat/login");
    let [wide, narrow] = h.render();
    assert_contains(&wide, "feat/login");
    assert_contains(&wide, "feat-login"); // path preview
    assert_contains(&narrow, "feat/login");
    h.key(KeyCode::Tab); // base
    h.key(KeyCode::Tab); // purpose
    h.chars("Login page");
    h.render();
    h.key(KeyCode::Enter);
    assert!(matches!(h.app.mode, Mode::Normal), "{:?}", h.app.mode);
    assert!(h.app.busy.is_none());
    assert_eq!(h.worktree_names(), ["main", "feat/login"]);
    assert_eq!(h.selected_name().as_deref(), Some("feat/login"));
    let login = h.key_of("feat/login");
    assert_eq!(login, WorktreeKey::Linked("feat-login".into()));
    assert_eq!(h.app.meta_of(&login).purpose, "Login page");
    let [wide, narrow] = h.render();
    assert_contains(&wide, "Login page");
    assert_contains(&narrow, "feat/login");

    // A second worktree via the same flow, then make it dirty.
    h.key(KeyCode::Char('n'));
    h.chars("bugfix");
    h.key(KeyCode::Enter);
    assert_eq!(h.selected_name().as_deref(), Some("bugfix"));
    let bugfix_path = h.app.selected().unwrap().info.path.clone();
    std::fs::write(bugfix_path.join("new.txt"), "x\n").unwrap();
    h.key(KeyCode::Char('r'));
    let dirty = h
        .app
        .selected()
        .and_then(|w| w.snapshot.ready())
        .is_some_and(|s| !s.status.is_clean());
    assert!(dirty, "bugfix should be dirty after refresh");
    h.render();

    // Filter narrows to the login worktree; Esc clears it.
    h.key(KeyCode::Char('/'));
    h.chars("login");
    assert_eq!(h.app.view.len(), 1);
    assert_eq!(h.selected_name().as_deref(), Some("feat/login"));
    let [wide, narrow] = h.render();
    assert_contains(&wide, "login");
    assert_contains(&narrow, "Worktrees 1/3");
    h.key(KeyCode::Enter);
    assert!(matches!(h.app.mode, Mode::Normal));
    h.key(KeyCode::Esc);
    assert_eq!(h.app.view.len(), 3);
    assert_eq!(h.selected_name().as_deref(), Some("feat/login"));

    // Edit metadata: purpose, state (→ review), tags, link.
    h.key(KeyCode::Char('e'));
    assert!(matches!(h.app.mode, Mode::EditMeta(_)));
    h.chars(" v2");
    h.key(KeyCode::Tab); // state
    h.key(KeyCode::Right);
    h.key(KeyCode::Tab); // tags
    h.chars("ui, #auth");
    h.key(KeyCode::Tab); // link
    h.chars("https://example.com/1");
    let [wide, narrow] = h.render();
    assert_contains(&wide, "Login page v2");
    assert_contains(&narrow, "review");
    h.key(KeyCode::Enter);
    let meta = h.app.meta_of(&login).into_owned();
    assert_eq!(meta.purpose, "Login page v2");
    assert_eq!(meta.state, WorkState::Review);
    assert_eq!(meta.tags, ["ui", "auth"]);
    assert_eq!(meta.link.as_deref(), Some("https://example.com/1"));
    let [wide, _] = h.render();
    assert_contains(&wide, "#ui");

    // Link and clipboard are terminal-bound effects left to the runtime.
    h.key(KeyCode::Char('u'));
    h.key(KeyCode::Char('y'));
    assert!(matches!(
        h.local.as_slice(),
        [Effect::OpenUrl(_), Effect::CopyToClipboard(_)]
    ));

    // State picker: move down one (review → blocked) and apply.
    h.key(KeyCode::Char('s'));
    assert!(matches!(h.app.mode, Mode::StatePicker { .. }));
    let [wide, narrow] = h.render();
    assert_contains(&wide, "planned");
    assert_contains(&narrow, "blocked");
    h.key(KeyCode::Char('j'));
    h.key(KeyCode::Enter);
    assert_eq!(h.app.meta_of(&login).state, WorkState::Blocked);

    // Pin and lock round-trip through git.
    h.key(KeyCode::Char('p'));
    assert!(h.app.meta_of(&login).pinned);
    h.key(KeyCode::Char('l'));
    assert!(h.app.selected().unwrap().info.locked.is_some());
    h.render();
    h.key(KeyCode::Char('l'));
    assert!(h.app.selected().unwrap().info.locked.is_none());

    // Everything above was persisted.
    let mut on_disk = h.workspace.load_meta().unwrap();
    assert_eq!(on_disk, h.app.meta);

    // An edit made outside the TUI (e.g. `wt set` in a shell opened with
    // `t`) is picked up on the next refresh and survives later saves.
    let mut external = on_disk.get_or_default(&login);
    external.purpose = "Edited elsewhere".into();
    on_disk.upsert(&login, external, NOW);
    h.workspace.save_meta(&on_disk).unwrap();
    h.key(KeyCode::Char('r'));
    assert_eq!(h.app.meta_of(&login).purpose, "Edited elsewhere");
    h.key(KeyCode::Char('p')); // unpin → save
    let saved = h.workspace.load_meta().unwrap();
    assert_eq!(saved.get(&login).unwrap().purpose, "Edited elsewhere");
    h.key(KeyCode::Char('p')); // pin again

    // Remove the dirty worktree: refused until forced, also deletes branch.
    h.key(KeyCode::Char('/'));
    h.chars("bugfix");
    h.key(KeyCode::Enter);
    assert_eq!(h.selected_name().as_deref(), Some("bugfix"));
    h.key(KeyCode::Char('d'));
    assert!(matches!(
        h.app.mode,
        Mode::Confirm {
            kind: ConfirmKind::Remove { dirty: true, .. },
            ..
        }
    ));
    h.render();
    h.key(KeyCode::Enter);
    let Mode::Confirm { hint, .. } = &h.app.mode else {
        panic!("dirty remove must not proceed without force")
    };
    assert!(hint.is_some());
    h.key(KeyCode::Char('f'));
    h.key(KeyCode::Char('b'));
    let [wide, narrow] = h.render();
    assert_contains(&wide, "[✓] force");
    assert_contains(&narrow, "bugfix");
    h.key(KeyCode::Char('y'));
    h.key(KeyCode::Esc); // clear filter
    assert_eq!(h.worktree_names(), ["main", "feat/login"]);
    assert!(!bugfix_path.exists());
    assert!(!git(&h.root, &["branch", "--list"]).contains("bugfix"));
    assert!(!h.app.meta.worktrees.contains_key("bugfix"));
    for screen in h.render() {
        // Only the footer toast ("Removed bugfix") may still mention it.
        let (body, footer) = screen.trim_end().rsplit_once('\n').unwrap();
        assert!(!body.contains("bugfix"), "{screen}");
        assert_contains(footer, "Removed bugfix");
    }

    // Prune after deleting a worktree directory behind git's back.
    let login_path = h.app.worktrees[1].info.path.clone();
    std::fs::remove_dir_all(&login_path).unwrap();
    h.key(KeyCode::Char('r'));
    assert!(h.app.worktrees[1].info.prunable.is_some());
    h.render();
    h.key(KeyCode::Char('P'));
    assert!(matches!(
        h.app.mode,
        Mode::Confirm {
            kind: ConfirmKind::Prune { orphans: 1 },
            ..
        }
    ));
    h.render();
    h.key(KeyCode::Char('y'));
    assert_eq!(h.worktree_names(), ["main"]);
    assert!(h.app.meta.worktrees.is_empty());
    assert!(h.workspace.load_meta().unwrap().worktrees.is_empty());
    h.render();

    // Enter selects the main worktree and quits.
    h.key(KeyCode::Enter);
    assert!(h.app.should_quit);
    assert_eq!(h.app.exit_path.as_deref(), Some(h.root.as_path()));
}

/// Install a fake `claude` that answers with stream-json: it echoes its
/// prompt (stdin) and whether it was asked to resume a session.
fn fake_claude(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("fake-claude");
    let script = r#"#!/bin/sh
prompt=$(cat)
resume=new
[ "$1" = --resume ] && resume="resumed $2"
printf '{"type":"system","subtype":"init","session_id":"sess-42"}\n'
printf '{"type":"assistant","session_id":"sess-42","message":{"content":[{"type":"tool_use","name":"Edit","input":{"file_path":"%s/src/lib.rs"}}]}}\n' "$(pwd)"
printf '{"type":"result","subtype":"success","is_error":false,"result":"Did: %s (%s)","num_turns":2,"total_cost_usd":0.05,"session_id":"sess-42"}\n' "$prompt" "$resume"
"#;
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn claude_prompt_runs_and_shows_status() {
    let bin = tempfile::tempdir().unwrap();
    let fake = fake_claude(bin.path());
    let mut h = Harness::with_config(Config {
        claude_command: fake.display().to_string(),
        ..Config::default()
    });
    let main = WorktreeKey::Main;
    assert!(h.app.claude_of(&main).is_none());

    // c → prompt form → Enter starts the run; the fake finishes at once.
    h.key(KeyCode::Char('c'));
    assert!(matches!(h.app.mode, Mode::ClaudePrompt(_)));
    h.chars("add a test");
    let [wide, narrow] = h.render();
    assert_contains(&wide, "Claude · main");
    assert_contains(&wide, "add a test");
    assert_contains(&narrow, "Prompt");
    h.key(KeyCode::Enter);
    assert!(matches!(h.app.mode, Mode::Normal), "{:?}", h.app.mode);

    // The waiter's exit message triggered a read; a tick poll would too.
    let run = h.app.claude_of(&main).cloned().expect("run recorded");
    assert_eq!(run.state, RunState::Succeeded, "{run:?}");
    assert_eq!(run.result.as_deref(), Some("Did: add a test (new)"));
    assert_eq!(run.session_id.as_deref(), Some("sess-42"));
    assert_eq!(run.activity.as_deref(), Some("Edit src/lib.rs"));
    let [wide, narrow] = h.render();
    assert_contains(&wide, "✻");
    assert_contains(&wide, "✻ done");
    assert_contains(&wide, "Did: add a test (new)");
    assert_contains(&wide, "2 turns · $0.05");
    assert_contains(&narrow, "✻");
    let run_dir = wt::claude::run_dir(&h.workspace.repo.common_dir, &main);
    assert!(run_dir.join("stream.jsonl").exists());

    // Follow-up continuing the session.
    h.key(KeyCode::Char('c'));
    h.chars("now docs");
    h.key(KeyCode::Tab);
    h.key(KeyCode::Right);
    let [wide, _] = h.render();
    assert_contains(&wide, "continue the last run's session");
    h.key(KeyCode::Enter);
    let run = h.app.claude_of(&main).cloned().expect("second run");
    assert_eq!(
        run.result.as_deref(),
        Some("Did: now docs (resumed sess-42)")
    );

    // C hands an interactive session to the runtime.
    h.key(KeyCode::Char('C'));
    assert!(matches!(
        h.local.as_slice(),
        [Effect::OpenClaude { session: Some(id), .. }] if id == "sess-42"
    ));

    // x dismisses the finished run and deletes its record.
    h.key(KeyCode::Char('x'));
    assert!(h.app.claude_of(&main).is_none());
    assert!(!run_dir.exists());
    let [wide, _] = h.render();
    assert!(!wide.contains("Claude ─"), "{wide}");

    // A fresh TUI session picks up a run left behind by an earlier one.
    h.key(KeyCode::Char('c'));
    h.chars("leave it");
    h.key(KeyCode::Enter);
    h.app = App::new(AppInit {
        repo_name: h.workspace.repo.name.clone(),
        path_ctx: h.workspace.path_context(),
        config: h.workspace.config.clone(),
        default_base: h.workspace.default_base(),
        meta: h.workspace.load_meta().unwrap(),
        now: NOW,
        has_remote: false,
    });
    assert!(h.app.claude_of(&main).is_none());
    let startup = h.app.startup_effects();
    h.run(startup);
    let run = h.app.claude_of(&main).expect("run picked up on startup");
    assert_eq!(run.result.as_deref(), Some("Did: leave it (new)"));
    let [wide, _] = h.render();
    assert_contains(&wide, "Did: leave it (new)");
}

#[test]
fn ctrl_c_and_q_quit() {
    let mut h = Harness::new();
    h.key_with(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(h.app.should_quit);
    assert!(h.app.exit_path.is_none());

    let mut h = Harness::new();
    h.key(KeyCode::Char('q'));
    assert!(h.app.should_quit);
    h.render();
}

#[test]
fn push_from_the_tui_publishes_the_branch() {
    let mut h = Harness::new();
    assert_eq!(h.selected_name().as_deref(), Some("main"));
    h.key(KeyCode::Char('O'));
    assert_contains(&h.render()[0], "no remote to push to");

    let origin = h.root.parent().unwrap().join("origin.git");
    git(&h.root, &["init", "-q", "--bare", origin.to_str().unwrap()]);
    git(
        &h.root,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    h.app.has_remote = true;
    h.key(KeyCode::Char('O'));
    assert_contains(&h.render()[0], "main: published main to origin");
    assert_eq!(
        git(&h.root, &["rev-parse", "origin/main"]),
        git(&h.root, &["rev-parse", "HEAD"])
    );
}

#[test]
fn switch_branch_and_rebase_from_the_tui() {
    let mut h = Harness::new();
    git(&h.root, &["branch", "topic"]);
    h.key(KeyCode::Char('r'));
    assert_eq!(h.selected_name().as_deref(), Some("main"));

    // Create a new branch in the main worktree, then switch to an existing one.
    h.key(KeyCode::Char('b'));
    assert!(matches!(h.app.mode, Mode::SwitchBranch(_)));
    assert_contains(&h.render()[0], "Switch branch · main");
    h.chars("feature");
    assert_contains(&h.render()[0], "checks out the remote branch feature");
    h.key(KeyCode::Enter);
    assert!(matches!(h.app.mode, Mode::Normal), "{:?}", h.app.mode);
    assert_eq!(git(&h.root, &["branch", "--show-current"]), "feature\n");
    assert_eq!(h.selected_name().as_deref(), Some("feature"));
    assert_contains(&h.render()[0], "main: created branch feature");

    h.key(KeyCode::Char('b'));
    h.chars("topic");
    h.key(KeyCode::Enter);
    assert_eq!(git(&h.root, &["branch", "--show-current"]), "topic\n");

    // main moves on; rebasing topic onto it replays topic's commit.
    std::fs::write(h.root.join("t.txt"), "t\n").unwrap();
    git(&h.root, &["add", "."]);
    git(&h.root, &["commit", "-q", "-m", "topic work"]);
    git(&h.root, &["update-ref", "refs/heads/main", "feature"]);
    let other = h.root.parent().unwrap().join("other");
    git(
        &h.root,
        &["worktree", "add", "-q", other.to_str().unwrap(), "main"],
    );
    std::fs::write(other.join("m.txt"), "m\n").unwrap();
    git(&other, &["add", "."]);
    git(&other, &["commit", "-q", "-m", "main work"]);
    h.key(KeyCode::Char('r'));
    let topic = h
        .app
        .view
        .iter()
        .position(|&i| h.app.worktrees[i].info.branch.as_deref() == Some("topic"));
    h.app.selected = topic.expect("topic listed");

    h.key(KeyCode::Char('B'));
    assert!(matches!(
        h.app.mode,
        Mode::Confirm {
            kind: ConfirmKind::Rebase { .. },
            ..
        }
    ));
    assert_contains(&h.render()[0], "Rebase topic onto main?");
    h.key(KeyCode::Char('y'));
    assert_contains(&h.render()[0], "rebased onto main (1 new commit there)");
    assert!(h.root.join("m.txt").exists() && h.root.join("t.txt").exists());
}

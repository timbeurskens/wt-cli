//! Headless end-to-end test of the interactive TUI.
//!
//! Builds an [`App`] exactly like the runtime does, executes its effects
//! synchronously with the real worker jobs against a throwaway repository,
//! drives it with key events, and renders every step with ratatui's
//! `TestBackend` at a wide (120×40) and a narrow (60×20) size.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Command;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use wt::app::{App, AppInit, ConfirmKind, Effect, Mode, Msg};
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

        let workspace = Workspace::open(&root, Config::default()).expect("open workspace");
        let app = App::new(AppInit {
            repo_name: workspace.repo.name.clone(),
            path_ctx: workspace.path_context(),
            config: workspace.config.clone(),
            default_base: workspace.default_base(),
            meta: workspace.load_meta().unwrap(),
            now: NOW,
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
                    .map(|(key, path)| worker::load_snapshot(repo, key, path, 10))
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
    assert_contains(&wide, "[x] force");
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

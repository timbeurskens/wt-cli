//! User configuration (`~/.config/wt/config.toml` on Linux, platform
//! equivalent elsewhere, override with `$WT_CONFIG`).

use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use path_clean::PathClean;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Environment variable overriding the config file location.
pub const CONFIG_ENV: &str = "WT_CONFIG";

/// Editor used when neither the config nor `$VISUAL`/`$EDITOR` name one.
const FALLBACK_EDITOR: &str = "vi";

/// Shell used when neither the config nor `$SHELL` name one.
const FALLBACK_SHELL: &str = "/bin/sh";

/// Placeholder in [`Config::editor`] replaced by the target path.
const PATH_PLACEHOLDER: &str = "{path}";

/// Documentation emitted above each key by [`Config::default_toml`], in
/// output order. Every serialized `Config` field must appear here (tested).
const FIELD_DOCS: &[(&str, &str)] = &[
    (
        "worktree_path",
        "Where new worktrees are created. Placeholders: {repo}, {repo_parent},\n\
         {repo_root}, {branch} (sanitized), {home}. A leading ~/ and $VARS are\n\
         expanded; relative paths are resolved against the repository root.",
    ),
    (
        "default_base",
        "Base ref for new branches. Empty = auto-detect: origin/HEAD, else the first\n\
          existing of main, master, trunk, develop.",
    ),
    (
        "editor",
        "Editor command, may include arguments. Empty = $VISUAL, then $EDITOR, then vi.\n\
         The path is appended as the last argument unless the command contains {path}.",
    ),
    (
        "editor_in_terminal",
        "Whether the editor runs inside the terminal (wt suspends while it runs).\n\
         Set to false for GUI editors such as `code` or `zed`.",
    ),
    (
        "shell",
        "Shell for \"open shell here\". Empty = $SHELL, then /bin/sh.",
    ),
    (
        "refresh_interval_secs",
        "Seconds between automatic status refreshes; 0 disables.",
    ),
    (
        "hide_done",
        "Hide worktrees in the `done` state by default.",
    ),
    (
        "recent_commits",
        "Number of recent commits shown in the detail pane.",
    ),
    (
        "claude_command",
        "Claude Code command for prompts run from the TUI (c), may include arguments.\n\
         wt appends `-p --output-format stream-json --verbose` and passes the prompt\n\
         on stdin. Headless runs cannot answer permission prompts, so pick a\n\
         permission mode here, e.g. `claude --permission-mode acceptEdits`.",
    ),
    (
        "github_refresh_secs",
        "Seconds between pull request / CI refreshes through the GitHub CLI (gh);\n\
         0 disables. Switched off automatically without gh, a GitHub remote or a login.",
    ),
    (
        "merge_style",
        "How `m` / `wt merge` (and review accept without a remote) merge a worktree's\n\
         branch into another worktree: \"merge\" (always a merge commit), \"ff\"\n\
         (fast-forward only) or \"squash\" (one commit).",
    ),
    (
        "theme",
        "Colours of the TUI: \"auto\" (Catppuccin in truecolor terminals, matched to a\n\
         dark or light background, else the terminal's ANSI colours), \"dark\",\n\
         \"light\" or \"ansi\". NO_COLOR turns colours off.",
    ),
    (
        "notify_command",
        "Command run (via sh) when a headless Claude run ends, even after wt has\n\
         exited. Empty = none. $WT_WORKTREE is the worktree path, $WT_EXIT_CODE\n\
         claude's exit status. macOS example:\n\
         osascript -e 'display notification \"Claude finished\" with title \"wt\"'",
    ),
    (
        "commit_instructions",
        "Style instructions for the commit messages wt writes (accepting a review,\n\
         merging uncommitted changes). When set, Claude (claude_command) writes each\n\
         message from the diff with these instructions as its system prompt.\n\
         Empty = the worktree's purpose. Example: \"Conventional commits, imperative mood.\"",
    ),
    (
        "pr_instructions",
        "Style instructions for the pull requests wt opens (accepting a review). When\n\
         set, Claude writes the title and description from the branch's commits and\n\
         diff. Empty = the purpose as title, the Claude prompt and summary as description.",
    ),
];

/// The `theme` setting: how the TUI is coloured.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeChoice {
    /// The Catppuccin palette in truecolor terminals, matched to the
    /// terminal's background; ANSI colours elsewhere.
    #[default]
    Auto,
    /// Catppuccin Mocha.
    Dark,
    /// Catppuccin Latte.
    Light,
    /// The terminal's 16 ANSI colours.
    Ansi,
}

/// Default [`Config::claude_command`]: auto mode, which approves or refuses
/// each tool call that needs permission on its own, since a headless run
/// cannot prompt.
pub const DEFAULT_CLAUDE_COMMAND: &str = "claude --permission-mode auto";

/// Default worktree location template. See [`render_worktree_path`].
pub const DEFAULT_WORKTREE_PATH: &str = "{repo_parent}/{repo}.worktrees/{branch}";

/// User configuration. Every field has a default; unknown keys are an error
/// (`deny_unknown_fields`) so typos surface early.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Template for new worktree paths. Placeholders: `{repo}`,
    /// `{repo_parent}`, `{repo_root}`, `{branch}` (sanitized), `{home}`;
    /// a leading `~/` expands to the home directory. Relative results are
    /// resolved against the repo root.
    pub worktree_path: String,
    /// Base ref for new branches. Empty → auto-detect (`Repo::default_base`).
    pub default_base: String,
    /// Editor command. Empty → `$VISUAL`, then `$EDITOR`, then `vi`.
    /// May include arguments; the worktree/file path is appended as the
    /// last argument unless the command contains `{path}`.
    pub editor: String,
    /// Whether the editor runs inside the terminal (TUI is suspended while
    /// it runs). Set to false for GUI editors like `code` or `zed`.
    pub editor_in_terminal: bool,
    /// Shell for "open shell here". Empty → `$SHELL`, then `/bin/sh`.
    pub shell: String,
    /// Seconds between automatic status refreshes; 0 disables.
    pub refresh_interval_secs: u64,
    /// Hide worktrees in the `done` state by default.
    pub hide_done: bool,
    /// Number of commits shown in the detail pane.
    pub recent_commits: usize,
    /// Claude Code command (program + arguments) for prompts run from the
    /// TUI; see [`crate::claude::run_argv`]. Blank → `claude`.
    pub claude_command: String,
    /// Seconds between PR/CI refreshes through `gh`; 0 disables.
    pub github_refresh_secs: u64,
    /// How local merges land; see [`crate::merge::MergeStyle`].
    pub merge_style: crate::merge::MergeStyle,
    /// TUI colours; see [`ThemeChoice`].
    pub theme: ThemeChoice,
    /// Shell command run when a headless Claude run ends (blank: none); see
    /// [`crate::claude::NOTIFY_ENV`].
    pub notify_command: String,
    /// Style instructions for commit messages written by Claude (blank:
    /// none, `wt` writes them); see [`crate::compose`].
    pub commit_instructions: String,
    /// Style instructions for pull requests written by Claude (blank:
    /// none); see [`crate::compose`].
    pub pr_instructions: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            worktree_path: DEFAULT_WORKTREE_PATH.to_owned(),
            default_base: String::new(),
            editor: String::new(),
            editor_in_terminal: true,
            shell: String::new(),
            refresh_interval_secs: 30,
            hide_done: false,
            recent_commits: 10,
            claude_command: DEFAULT_CLAUDE_COMMAND.to_owned(),
            github_refresh_secs: 120,
            merge_style: crate::merge::MergeStyle::Merge,
            theme: ThemeChoice::Auto,
            notify_command: String::new(),
            commit_instructions: String::new(),
            pr_instructions: String::new(),
        }
    }
}

impl Config {
    /// Default config file location: `$WT_CONFIG` if set, else
    /// `directories::ProjectDirs::from("", "", "wt")` config dir +
    /// `config.toml`. `None` if no home directory can be determined.
    pub fn default_path() -> Option<PathBuf> {
        default_path_with(std::env::var_os(CONFIG_ENV))
    }

    /// Load from `path`; a missing file yields `Config::default()`.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text, path),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(Error::io(path, e)),
        }
    }

    /// Parse config `text`; `origin` is only used for error messages.
    pub fn parse(text: &str, origin: &Path) -> Result<Self> {
        toml::from_str(text).map_err(|source| Error::TomlDe {
            path: origin.to_owned(),
            source,
        })
    }

    /// Load from `default_path()` or fall back to defaults.
    pub fn load_default() -> Result<Self> {
        match Self::default_path() {
            Some(p) => Self::load(&p),
            None => Ok(Self::default()),
        }
    }

    /// A commented TOML document with every option at its default value
    /// (used by `wt config --default`). Must round-trip through `load`.
    pub fn default_toml() -> String {
        let mut out = String::from(
            "# wt configuration. Every option is shown at its default value.\n\
             # Unknown keys are rejected, so typos are reported.\n",
        );
        let Ok(toml::Value::Table(table)) = toml::Value::try_from(Self::default()) else {
            // `Config` consists solely of strings, bools and integers, which
            // always serialize to a TOML table; this branch is unreachable.
            return out;
        };
        for (key, doc) in FIELD_DOCS {
            let Some(value) = table.get(*key) else {
                continue;
            };
            out.push('\n');
            for line in doc.lines() {
                out.push_str("# ");
                out.push_str(line.trim());
                out.push('\n');
            }
            // Writing into a `String` is infallible.
            let _ = writeln!(out, "{key} = {value}");
        }
        out
    }

    /// Resolve the editor command into argv (program + args) per the rules
    /// on [`Config::editor`], split with `shell_words::split` (falling back
    /// to whitespace splitting on parse error), substituting `{path}` in any
    /// argument or else appending `path`.
    pub fn editor_command(&self, path: &Path) -> Vec<String> {
        let visual = std::env::var("VISUAL").ok();
        let editor = std::env::var("EDITOR").ok();
        self.editor_command_with(path, visual.as_deref(), editor.as_deref())
    }

    /// [`Config::editor_command`] with explicit `$VISUAL` / `$EDITOR` values
    /// (pure; used for testing).
    pub fn editor_command_with(
        &self,
        path: &Path,
        env_visual: Option<&str>,
        env_editor: Option<&str>,
    ) -> Vec<String> {
        let command = first_non_blank([Some(self.editor.as_str()), env_visual, env_editor])
            .unwrap_or(FALLBACK_EDITOR);
        build_editor_argv(command, path)
    }

    /// [`Config::claude_command`] split into argv with `shell_words`
    /// (whitespace splitting on parse error); blank → `["claude"]`.
    pub fn claude_argv(&self) -> Vec<String> {
        split_command(&self.claude_command, crate::claude::DEFAULT_PROGRAM)
    }

    /// [`Config::notify_command`], or `None` when blank.
    pub fn notify(&self) -> Option<&str> {
        first_non_blank([Some(self.notify_command.as_str())])
    }

    /// Resolve the shell program per the rules on [`Config::shell`].
    pub fn shell_program(&self) -> String {
        let env_shell = std::env::var("SHELL").ok();
        self.shell_program_with(env_shell.as_deref())
    }

    /// [`Config::shell_program`] with an explicit `$SHELL` value (pure).
    pub fn shell_program_with(&self, env_shell: Option<&str>) -> String {
        first_non_blank([Some(self.shell.as_str()), env_shell])
            .unwrap_or(FALLBACK_SHELL)
            .to_owned()
    }
}

/// [`Config::default_path`] with an explicit `$WT_CONFIG` value.
fn default_path_with(env_override: Option<OsString>) -> Option<PathBuf> {
    if let Some(p) = env_override.filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    directories::ProjectDirs::from("", "", "wt").map(|d| d.config_dir().join("config.toml"))
}

/// First candidate that is present and not blank, trimmed.
fn first_non_blank<'a>(candidates: impl IntoIterator<Item = Option<&'a str>>) -> Option<&'a str> {
    candidates
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
}

/// Split a configured `command` into argv with `shell_words` (whitespace
/// splitting on parse error); blank → `[fallback]`.
fn split_command(command: &str, fallback: &str) -> Vec<String> {
    let argv = shell_words::split(command)
        .unwrap_or_else(|_| command.split_whitespace().map(str::to_owned).collect());
    if argv.is_empty() {
        vec![fallback.to_owned()]
    } else {
        argv
    }
}

/// Split `command` into argv and insert `path` (see [`Config::editor`]).
fn build_editor_argv(command: &str, path: &Path) -> Vec<String> {
    let mut argv = split_command(command, FALLBACK_EDITOR);
    let path = path.to_string_lossy();
    if argv.iter().any(|a| a.contains(PATH_PLACEHOLDER)) {
        for arg in &mut argv {
            *arg = arg.replace(PATH_PLACEHOLDER, &path);
        }
    } else {
        argv.push(path.into_owned());
    }
    argv
}

/// Values substituted into [`Config::worktree_path`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathContext {
    pub repo_name: String,
    /// Main worktree root.
    pub repo_root: PathBuf,
    /// Home directory, if known (for `{home}` and `~/`).
    pub home: Option<PathBuf>,
}

/// Turn a branch name into a safe single path component: `/` and any char
/// that is not alphanumeric, `-`, `_` or `.` become `-`; runs of `-` collapse;
/// leading/trailing `-`/`.` are trimmed; empty → `"worktree"`.
pub fn sanitize_branch(branch: &str) -> String {
    let mut out = String::with_capacity(branch.len());
    for c in branch.chars() {
        let c = if c.is_alphanumeric() || matches!(c, '-' | '_' | '.') {
            c
        } else {
            '-'
        };
        if c == '-' && out.ends_with('-') {
            continue;
        }
        out.push(c);
    }
    let trimmed = out.trim_matches(|c| c == '-' || c == '.');
    if trimmed.is_empty() {
        "worktree".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Render the worktree path template for `branch` (see [`Config::worktree_path`]).
/// Substitutes the `{…}` placeholders, then expands `~`/`$VARS` with
/// `shellexpand` (unknown variables are left verbatim), resolves relative
/// results against `ctx.repo_root`, and normalizes with `path_clean`.
pub fn render_worktree_path(template: &str, ctx: &PathContext, branch: &str) -> PathBuf {
    render_worktree_path_with(template, ctx, branch, |var| std::env::var(var).ok())
}

/// [`render_worktree_path`] with an explicit environment lookup (pure).
///
/// `~`/`$VAR` expansion runs on the template *before* placeholders are
/// substituted, so `$` or `~` inside the repository path or branch can
/// never be re-interpreted; for ordinary templates the result is the same
/// as substituting first.
pub fn render_worktree_path_with(
    template: &str,
    ctx: &PathContext,
    branch: &str,
    env: impl FnMut(&str) -> Option<String>,
) -> PathBuf {
    let home = ctx
        .home
        .as_deref()
        .map(|h| h.to_string_lossy().into_owned());
    let expanded = shellexpand::full_with_context_no_errors(template, || home.clone(), env);

    let repo_root = ctx.repo_root.to_string_lossy();
    let repo_parent = ctx
        .repo_root
        .parent()
        .unwrap_or(&ctx.repo_root)
        .to_string_lossy();
    let mut rendered = expanded
        .replace("{repo_parent}", &repo_parent)
        .replace("{repo_root}", &repo_root)
        .replace("{repo}", &ctx.repo_name)
        .replace("{branch}", &sanitize_branch(branch));
    if let Some(home) = &home {
        rendered = rendered.replace("{home}", home);
    }

    let path = PathBuf::from(rendered);
    if path.is_absolute() {
        path.clean()
    } else {
        ctx.repo_root.join(path).clean()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> PathContext {
        PathContext {
            repo_name: "proj".into(),
            repo_root: PathBuf::from("/src/proj"),
            home: Some(PathBuf::from("/home/me")),
        }
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn render(template: &str, branch: &str) -> PathBuf {
        render_worktree_path_with(template, &ctx(), branch, no_env)
    }

    #[test]
    fn default_toml_round_trips_to_default() {
        let text = Config::default_toml();
        assert_eq!(
            Config::parse(&text, Path::new("x")).unwrap(),
            Config::default()
        );
        assert!(text.lines().any(|l| l.starts_with('#')));
    }

    #[test]
    fn default_toml_documents_every_field() {
        let toml::Value::Table(table) = toml::Value::try_from(Config::default()).unwrap() else {
            panic!("config is not a table");
        };
        for key in table.keys() {
            assert!(
                FIELD_DOCS.iter().any(|(k, _)| k == key),
                "undocumented key {key}"
            );
            assert!(
                Config::default_toml().contains(&format!("\n{key} = ")),
                "missing {key}"
            );
        }
    }

    #[test]
    fn load_missing_file_is_default() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            Config::load(&dir.path().join("none.toml")).unwrap(),
            Config::default()
        );
    }

    #[test]
    fn load_partial_file_keeps_other_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "hide_done = true\neditor = \"hx\"\n").unwrap();
        let cfg = Config::load(&path).unwrap();
        assert!(cfg.hide_done);
        assert_eq!(cfg.editor, "hx");
        assert_eq!(cfg.recent_commits, Config::default().recent_commits);
    }

    #[test]
    fn unknown_key_is_toml_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "hide_don = true\n").unwrap();
        match Config::load(&path) {
            Err(Error::TomlDe { path: p, source }) => {
                assert_eq!(p, path);
                assert!(source.to_string().contains("hide_don"), "{source}");
            }
            other => panic!("expected TomlDe, got {other:?}"),
        }
    }

    #[test]
    fn default_path_prefers_env_override() {
        assert_eq!(
            default_path_with(Some("/tmp/wt.toml".into())),
            Some(PathBuf::from("/tmp/wt.toml"))
        );
        if let Some(p) = default_path_with(Some(OsString::new())) {
            assert!(p.ends_with("config.toml"));
        }
        if let Some(p) = default_path_with(None) {
            assert!(p.ends_with("config.toml"));
        }
    }

    #[test]
    fn editor_resolution_order() {
        let p = Path::new("/w/t");
        let mut cfg = Config::default();
        assert_eq!(cfg.editor_command_with(p, None, None), ["vi", "/w/t"]);
        assert_eq!(
            cfg.editor_command_with(p, None, Some("nano")),
            ["nano", "/w/t"]
        );
        assert_eq!(
            cfg.editor_command_with(p, Some("hx"), Some("nano")),
            ["hx", "/w/t"]
        );
        assert_eq!(
            cfg.editor_command_with(p, Some("  "), Some("nano")),
            ["nano", "/w/t"]
        );
        cfg.editor = "code --wait".into();
        assert_eq!(
            cfg.editor_command_with(p, Some("hx"), None),
            ["code", "--wait", "/w/t"]
        );
    }

    #[test]
    fn editor_path_placeholder_and_quoting() {
        let cfg = Config {
            editor: "emacs -nw '--eval=(x)' +{path}:1".into(),
            ..Config::default()
        };
        assert_eq!(
            cfg.editor_command_with(Path::new("/a b"), None, None),
            ["emacs", "-nw", "--eval=(x)", "+/a b:1"]
        );
        let cfg = Config {
            editor: "\"/Apps/My Editor\" -f".into(),
            ..Config::default()
        };
        assert_eq!(
            cfg.editor_command_with(Path::new("p"), None, None),
            ["/Apps/My Editor", "-f", "p"]
        );
    }

    #[test]
    fn editor_unbalanced_quotes_fall_back_to_whitespace_split() {
        let cfg = Config {
            editor: "ed 'oops".into(),
            ..Config::default()
        };
        assert_eq!(
            cfg.editor_command_with(Path::new("p"), None, None),
            ["ed", "'oops", "p"]
        );
    }

    #[test]
    fn shell_resolution_order() {
        let mut cfg = Config::default();
        assert_eq!(cfg.shell_program_with(None), "/bin/sh");
        assert_eq!(cfg.shell_program_with(Some("")), "/bin/sh");
        assert_eq!(cfg.shell_program_with(Some("/bin/zsh")), "/bin/zsh");
        cfg.shell = "fish".into();
        assert_eq!(cfg.shell_program_with(Some("/bin/zsh")), "fish");
    }

    #[test]
    fn claude_argv_splits_and_defaults() {
        let mut cfg = Config::default();
        assert_eq!(cfg.claude_argv(), ["claude", "--permission-mode", "auto"]);
        cfg.claude_command = "  ".into();
        assert_eq!(cfg.claude_argv(), ["claude"]);
        cfg.claude_command = "claude --append-system-prompt 'be brief'".into();
        assert_eq!(
            cfg.claude_argv(),
            ["claude", "--append-system-prompt", "be brief"]
        );
        cfg.claude_command = "claude 'oops".into();
        assert_eq!(cfg.claude_argv(), ["claude", "'oops"]);
    }

    #[test]
    fn sanitize_branch_cases() {
        assert_eq!(sanitize_branch("feature/login-page"), "feature-login-page");
        assert_eq!(sanitize_branch("fix//a  b"), "fix-a-b");
        assert_eq!(sanitize_branch("-.weird.-"), "weird");
        assert_eq!(sanitize_branch("v1.2_rc"), "v1.2_rc");
        assert_eq!(sanitize_branch("../../etc"), "etc");
        assert_eq!(sanitize_branch("héllo/wörld"), "héllo-wörld");
        assert_eq!(sanitize_branch(""), "worktree");
        assert_eq!(sanitize_branch("///"), "worktree");
        assert_eq!(sanitize_branch(".."), "worktree");
    }

    #[test]
    fn render_default_template() {
        assert_eq!(
            render(DEFAULT_WORKTREE_PATH, "feat/x"),
            PathBuf::from("/src/proj.worktrees/feat-x")
        );
    }

    #[test]
    fn render_placeholders_and_home() {
        assert_eq!(
            render("{home}/wt/{repo}/{branch}", "b"),
            PathBuf::from("/home/me/wt/proj/b")
        );
        assert_eq!(render("~/wt/{branch}", "b"), PathBuf::from("/home/me/wt/b"));
        assert_eq!(
            render("{repo_root}/../x/{branch}", "b"),
            PathBuf::from("/src/x/b")
        );
    }

    #[test]
    fn render_relative_is_joined_to_repo_root() {
        assert_eq!(
            render(".worktrees/{branch}", "b"),
            PathBuf::from("/src/proj/.worktrees/b")
        );
        assert_eq!(
            render("../{repo}-{branch}", "b"),
            PathBuf::from("/src/proj-b")
        );
    }

    #[test]
    fn render_env_vars_known_and_unknown() {
        let env = |v: &str| (v == "WT_BASE").then(|| "/data".to_owned());
        assert_eq!(
            render_worktree_path_with("$WT_BASE/{branch}", &ctx(), "b", env),
            PathBuf::from("/data/b")
        );
        assert_eq!(
            render_worktree_path_with("${WT_BASE}/x/$NOPE/{branch}", &ctx(), "b", env),
            PathBuf::from("/data/x/$NOPE/b")
        );
    }

    #[test]
    fn render_without_home_leaves_tilde_relative() {
        let ctx = PathContext {
            home: None,
            ..ctx()
        };
        assert_eq!(
            render_worktree_path_with("~/w/{branch}", &ctx, "b", no_env),
            PathBuf::from("/src/proj/~/w/b")
        );
    }

    #[test]
    fn render_does_not_reexpand_substituted_values() {
        let ctx = PathContext {
            repo_root: PathBuf::from("/x/$HOME/r"),
            ..ctx()
        };
        let env = |_: &str| Some("BAD".to_owned());
        assert_eq!(
            render_worktree_path_with("{repo_root}/{branch}", &ctx, "b", env),
            PathBuf::from("/x/$HOME/r/b")
        );
    }
}

//! Command-line interface (clap) and non-interactive subcommands.

use std::fmt::Write as _;
use std::io::{self, IsTerminal as _, Read as _, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, bail};
use clap::{Args, CommandFactory, Parser, Subcommand};
use rayon::prelude::*;
use serde::Serialize;
use unicode_truncate::UnicodeTruncateStr;
use unicode_width::UnicodeWidthStr;

use crate::claude::{self, ClaudeRun};
use crate::compose::Writer;
use crate::config::Config;
use crate::git::{CommitInfo, NewWorktree, StatusSummary, validate_branch_name};
use crate::github::{self, PullRequest};
use crate::merge::{self, MergeRequest, MergeStyle};
use crate::meta::{MergeRecord, WorkState, WorktreeMeta, parse_tags};
use crate::model::WorktreeKey;
use crate::review;
use crate::runtime::{self, RunOptions};
use crate::semantic::{ChangedFile, EntityDiff, SemanticSummary};
use crate::shell::{self, Shell};
use crate::sync::{self, SyncOp};
use crate::timefmt;
use crate::worker;
use crate::workspace::{Entry, Workspace};

/// Manage git worktrees together with their purpose and workflow status.
///
/// Without a subcommand, opens the interactive TUI. Pressing Enter there
/// selects a worktree; with the shell integration (`wt init <shell>`) your
/// shell then changes into it.
#[derive(Debug, Parser)]
#[command(name = "wt", version, about, max_term_width = 100)]
pub struct Cli {
    /// Run as if wt was started in <DIR>.
    #[arg(short = 'C', global = true, value_name = "DIR")]
    pub dir: Option<PathBuf>,

    /// Write the selected worktree path to <FILE> (used by the shell integration).
    #[arg(long, global = true, value_name = "FILE")]
    pub cd_file: Option<PathBuf>,

    /// Configuration file [default: `$WT_CONFIG` or the platform config dir].
    #[arg(long, global = true, value_name = "FILE")]
    pub config: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Subcommands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// List worktrees with their state, purpose and git status.
    #[command(visible_alias = "ls")]
    List {
        /// Emit JSON instead of a table.
        #[arg(long)]
        json: bool,
        /// Only show worktrees in this state.
        #[arg(long, value_name = "STATE", value_parser = parse_state)]
        state: Option<WorkState>,
        /// Also fetch pull requests and CI status with the GitHub CLI (gh).
        #[arg(long)]
        prs: bool,
    },
    /// Create a worktree (checking out BRANCH, or creating it from a base).
    New(NewArgs),
    /// Select a worktree to cd into (prints its path without the shell integration).
    Go {
        /// Branch, directory name, key, path or fuzzy text.
        query: String,
    },
    /// Print the path of a worktree.
    Path {
        /// Branch, directory name, key, path or fuzzy text.
        query: String,
    },
    /// Update the metadata of a worktree (default: the current one).
    Set(SetArgs),
    /// Show details of a worktree (default: the current one).
    Show {
        /// Branch, directory name, key, path or fuzzy text.
        query: Option<String>,
    },
    /// List the functions, types and sections a worktree changed since its
    /// base (committed, uncommitted and untracked work).
    Diff {
        /// Worktree [default: the one containing the current directory].
        query: Option<String>,
        /// Compare against this ref [default: the base branch].
        #[arg(long, value_name = "REF")]
        base: Option<String>,
        /// Emit JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Remove a worktree and its metadata.
    #[command(visible_alias = "remove")]
    Rm {
        /// Branch, directory name, key, path or fuzzy text.
        query: String,
        /// Remove even with uncommitted changes (and force-delete the branch).
        #[arg(short, long)]
        force: bool,
        /// Also delete the worktree's branch.
        #[arg(short = 'b', long)]
        delete_branch: bool,
    },
    /// Prune stale worktree entries and drop orphaned metadata.
    Prune,
    /// Merge a worktree's branch into another worktree (default: the current
    /// worktree into the one with the base branch).
    Merge(MergeArgs),
    /// Push a worktree's branch (default: the current worktree), publishing
    /// it when the remote does not have it yet. Never opens a pull request.
    Push {
        /// Worktree to push [default: the one containing the current directory].
        query: Option<String>,
    },
    /// Remove merged worktrees and their branches: PR merged on GitHub, or
    /// merged by `wt merge` — and unchanged since.
    Clean {
        /// Only show what would be removed.
        #[arg(short = 'n', long)]
        dry_run: bool,
    },
    /// Print the shell integration script (eval it in your shell rc).
    Init {
        /// Target shell.
        shell: Shell,
    },
    /// Print shell completions.
    Completions {
        /// Target shell.
        shell: clap_complete::Shell,
    },
    /// Show the effective configuration.
    Config {
        /// Print the configuration file path instead.
        #[arg(long, conflicts_with = "default")]
        path: bool,
        /// Print a commented configuration with every default value.
        #[arg(long)]
        default: bool,
    },
}

/// Arguments of `wt merge`.
#[derive(Debug, Args)]
pub struct MergeArgs {
    /// Worktree to merge [default: the one containing the current directory].
    pub query: Option<String>,
    /// Worktree to merge into [default: the one with the base branch checked
    /// out, else the main worktree].
    #[arg(long, value_name = "QUERY")]
    pub into: Option<String>,
    /// merge (always a merge commit), ff (fast-forward only) or squash
    /// [default: config `merge_style`].
    #[arg(long, value_parser = parse_style)]
    pub style: Option<MergeStyle>,
    /// Commit uncommitted changes in the source worktree first.
    #[arg(long)]
    pub commit: bool,
    /// Subject for that commit and the merge [default: the worktree's purpose].
    #[arg(short, long)]
    pub message: Option<String>,
}

fn parse_style(s: &str) -> Result<MergeStyle, String> {
    s.parse()
}

/// Arguments of `wt new`.
#[derive(Debug, Args)]
pub struct NewArgs {
    /// Branch to check out; created if it does not exist.
    pub branch: String,
    /// Start point for a new branch [default: config `default_base`, auto-detected].
    #[arg(long, value_name = "REF")]
    pub base: Option<String>,
    /// Why this worktree exists.
    #[arg(short, long)]
    pub purpose: Option<String>,
    /// Initial workflow state.
    #[arg(short, long, value_parser = parse_state)]
    pub state: Option<WorkState>,
    /// Tag (repeatable; comma separated lists allowed).
    #[arg(short, long = "tag", value_name = "TAG")]
    pub tags: Vec<String>,
    /// Checkout directory [default: from the `worktree_path` template].
    #[arg(long)]
    pub path: Option<PathBuf>,
    /// Issue / PR / ticket URL.
    #[arg(short, long, value_name = "URL")]
    pub link: Option<String>,
}

/// Arguments of `wt set`.
#[derive(Debug, Args)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent command-line switches"
)]
pub struct SetArgs {
    /// Worktree to update [default: the one containing the current directory].
    pub query: Option<String>,
    /// One-line description of why the worktree exists.
    #[arg(short, long)]
    pub purpose: Option<String>,
    /// Workflow state.
    #[arg(short, long, value_parser = parse_state)]
    pub state: Option<WorkState>,
    /// Add a tag (repeatable; comma separated lists allowed).
    #[arg(short, long = "tag", value_name = "TAG")]
    pub tags: Vec<String>,
    /// Remove all tags (before adding any given with --tag).
    #[arg(long)]
    pub clear_tags: bool,
    /// Issue / PR / ticket URL.
    #[arg(short, long, value_name = "URL", conflicts_with = "clear_link")]
    pub link: Option<String>,
    /// Remove the link.
    #[arg(long)]
    pub clear_link: bool,
    /// Pin the worktree to the top of the list.
    #[arg(long, conflicts_with = "unpin")]
    pub pin: bool,
    /// Unpin the worktree.
    #[arg(long)]
    pub unpin: bool,
    /// Replace the notes ("-" reads them from stdin).
    #[arg(long, value_name = "TEXT")]
    pub notes: Option<String>,
}

fn parse_state(s: &str) -> Result<WorkState, String> {
    // The error already lists every valid state.
    s.parse::<WorkState>()
}

/// Binary entry point: parse args, run the TUI or a subcommand, and map
/// errors to a non-zero exit code with a concise `wt: error: …` message.
pub fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) if is_broken_pipe(&err) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("wt: error: {}", error_chain(&err));
            ExitCode::FAILURE
        }
    }
}

/// Join an error's causes with `": "`, skipping causes whose text is
/// already part of the previous message (library errors often embed their
/// source in their own message).
fn error_chain(err: &anyhow::Error) -> String {
    let mut out = String::new();
    let mut previous = String::new();
    for cause in err.chain() {
        let text = cause.to_string();
        if previous.contains(&text) {
            continue;
        }
        if !out.is_empty() {
            out.push_str(": ");
        }
        out.push_str(&text);
        previous = text;
    }
    out
}

fn is_broken_pipe(err: &anyhow::Error) -> bool {
    err.chain()
        .filter_map(|c| c.downcast_ref::<io::Error>())
        .any(|e| e.kind() == io::ErrorKind::BrokenPipe)
}

/// Run a parsed command line, writing normal output to stdout.
pub fn run(cli: Cli) -> anyhow::Result<()> {
    let ctx = Ctx::new(&cli)?;
    let Some(command) = cli.command else {
        return run_tui(&ctx);
    };
    let stdout = io::stdout();
    let mut out = stdout.lock();
    match command {
        Command::List { json, state, prs } => cmd_list(&ctx, json, state, prs, &mut out),
        Command::New(args) => cmd_new(&ctx, &args, &mut out),
        Command::Go { query } => {
            let entry = ctx.workspace()?.resolve(&query, &ctx.cwd)?;
            ctx.emit_path(&entry.info.path, false, &mut out)
        }
        Command::Path { query } => {
            let entry = ctx.workspace()?.resolve(&query, &ctx.cwd)?;
            writeln!(out, "{}", entry.info.path.display())?;
            Ok(())
        }
        Command::Set(args) => cmd_set(&ctx, &args, &mut out),
        Command::Show { query } => cmd_show(&ctx, query.as_deref(), &mut out),
        Command::Diff { query, base, json } => {
            cmd_diff(&ctx, query.as_deref(), base.as_deref(), json, &mut out)
        }
        Command::Rm {
            query,
            force,
            delete_branch,
        } => cmd_rm(&ctx, &query, force, delete_branch, &mut out),
        Command::Prune => cmd_prune(&ctx, &mut out),
        Command::Merge(args) => cmd_merge(&ctx, &args, &mut out),
        Command::Push { query } => cmd_push(&ctx, query.as_deref(), &mut out),
        Command::Clean { dry_run } => cmd_clean(&ctx, dry_run, &mut out),
        Command::Init { shell } => {
            out.write_all(shell::init_script(shell).as_bytes())?;
            Ok(())
        }
        Command::Completions { shell } => {
            clap_complete::generate(shell, &mut Cli::command(), "wt", &mut out);
            Ok(())
        }
        Command::Config { path, default } => cmd_config(&ctx, path, default, &mut out),
    }
}

/// Global options resolved once.
struct Ctx {
    /// Effective working directory (`-C` applied).
    cwd: PathBuf,
    cd_file: Option<PathBuf>,
    /// Explicit `--config`, if any.
    config_path: Option<PathBuf>,
}

impl Ctx {
    fn new(cli: &Cli) -> anyhow::Result<Self> {
        let process_cwd = std::env::current_dir().context("cannot determine current directory")?;
        let cwd = match &cli.dir {
            Some(dir) => path_clean::clean(process_cwd.join(dir)),
            None => process_cwd.clone(),
        };
        let absolute = |p: &PathBuf| process_cwd.join(p);
        Ok(Self {
            cwd,
            cd_file: cli.cd_file.as_ref().map(absolute),
            config_path: cli.config.as_ref().map(absolute),
        })
    }

    fn config_file(&self) -> Option<PathBuf> {
        self.config_path.clone().or_else(Config::default_path)
    }

    fn config(&self) -> anyhow::Result<Config> {
        Ok(match &self.config_path {
            Some(path) => {
                if !path.exists() {
                    bail!("config file {} does not exist", path.display());
                }
                Config::load(path)?
            }
            None => Config::load_default()?,
        })
    }

    fn workspace(&self) -> anyhow::Result<Workspace> {
        Ok(Workspace::open(&self.cwd, self.config()?)?)
    }

    /// Hand a selected path to the shell: write it to the cd-file when one
    /// was given (and also print it if `always_print`), else print it.
    fn emit_path(
        &self,
        path: &Path,
        always_print: bool,
        out: &mut dyn Write,
    ) -> anyhow::Result<()> {
        if let Some(file) = &self.cd_file {
            std::fs::write(file, path.as_os_str().as_encoded_bytes())
                .with_context(|| format!("cannot write cd file {}", file.display()))?;
            if !always_print {
                return Ok(());
            }
        }
        writeln!(out, "{}", path.display())?;
        Ok(())
    }
}

fn run_tui(ctx: &Ctx) -> anyhow::Result<()> {
    if !io::stdout().is_terminal() {
        bail!(
            "the TUI needs a terminal on stdout; to cd into the chosen worktree, \
             use the shell integration (`wt init <shell>`) instead of capturing output"
        );
    }
    let chosen = runtime::run(RunOptions {
        start_dir: ctx.cwd.clone(),
        config: ctx.config()?,
    })?;
    if let Some(path) = chosen {
        ctx.emit_path(&path, false, &mut io::stdout().lock())?;
    }
    Ok(())
}

// ---------------------------------------------------------------- list

/// Stable JSON shape of one worktree in `wt list --json`.
#[derive(Debug, Serialize)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "flat, stable JSON output shape"
)]
struct ListItem<'a> {
    name: String,
    key: String,
    path: &'a Path,
    branch: Option<&'a str>,
    head: Option<&'a str>,
    is_main: bool,
    is_bare: bool,
    is_detached: bool,
    locked: Option<&'a str>,
    prunable: Option<&'a str>,
    purpose: &'a str,
    state: WorkState,
    tags: &'a [String],
    notes: &'a str,
    link: Option<&'a str>,
    pinned: bool,
    created_at: Option<i64>,
    updated_at: Option<i64>,
    /// `null` when the status could not be determined (see `status_error`).
    status: Option<StatusJson<'a>>,
    status_error: Option<&'a str>,
    /// Latest headless Claude run (`null` if none).
    claude: Option<&'a ClaudeRun>,
    /// Pull request of the branch: absent without `--prs`, `null` when the
    /// branch has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[allow(
        clippy::option_option,
        reason = "absent and null mean different things"
    )]
    pr: Option<Option<&'a PullRequest>>,
    /// Local merge recorded by `wt merge` (`null` if none).
    merged: Option<&'a MergeRecord>,
}

#[derive(Debug, Serialize)]
struct StatusJson<'a> {
    clean: bool,
    staged: u32,
    modified: u32,
    untracked: u32,
    conflicted: u32,
    upstream: Option<&'a str>,
    ahead: Option<u32>,
    behind: Option<u32>,
}

type StatusResult = Option<Result<StatusSummary, String>>;

fn cmd_list(
    ctx: &Ctx,
    json: bool,
    state: Option<WorkState>,
    with_prs: bool,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let ws = ctx.workspace()?;
    // The `gh` round trip runs alongside the local scan.
    let (prs, scan) = rayon::join(
        || with_prs.then(|| fetch_prs(&ws)),
        || -> anyhow::Result<_> {
            let entries: Vec<Entry> = ws
                .list_with_meta()?
                .into_iter()
                .filter(|e| state.is_none_or(|s| e.meta.state == s))
                .collect();
            let (statuses, runs): (Vec<StatusResult>, Vec<Option<ClaudeRun>>) = entries
                .par_iter()
                .map(|e| {
                    let status = e
                        .info
                        .has_checkout()
                        .then(|| ws.repo.status(&e.info.path).map_err(|err| err.to_string()));
                    (status, claude_run(&ws, &e.info.key))
                })
                .unzip();
            Ok((entries, statuses, runs))
        },
    );
    let (entries, statuses, runs) = scan?;
    let pr_of = |e: &Entry| {
        prs.as_ref()
            .map(|map| e.info.branch.as_ref().and_then(|b| map.get(b)))
    };
    if json {
        let items: Vec<ListItem<'_>> = entries
            .iter()
            .zip(&statuses)
            .zip(&runs)
            .map(|((e, s), run)| ListItem {
                pr: pr_of(e),
                ..list_item(e, s, run.as_ref())
            })
            .collect();
        serde_json::to_writer_pretty(&mut *out, &items)?;
        writeln!(out)?;
    } else {
        let rows: Vec<[String; 7]> = entries
            .iter()
            .zip(&statuses)
            .zip(&runs)
            .map(|((e, s), run)| {
                let mut row = table_row(e, s, run.as_ref());
                if let Some(pr) = pr_of(e).flatten() {
                    let _ = write!(row[2], " [PR #{} {}]", pr.number, pr_summary(pr));
                }
                row
            })
            .collect();
        write_table(out, &rows)?;
    }
    Ok(())
}

/// The worktree's latest Claude run; unreadable records count as none.
fn claude_run(ws: &Workspace, key: &WorktreeKey) -> Option<ClaudeRun> {
    claude::read(&claude::run_dir(&ws.repo.common_dir, key))
        .ok()
        .flatten()
}

fn list_item<'a>(
    e: &'a Entry,
    status: &'a StatusResult,
    run: Option<&'a ClaudeRun>,
) -> ListItem<'a> {
    let (status, status_error) = match status {
        Some(Ok(s)) => (
            Some(StatusJson {
                clean: s.is_clean(),
                staged: s.staged,
                modified: s.modified,
                untracked: s.untracked,
                conflicted: s.conflicted,
                upstream: s.upstream.as_deref(),
                ahead: s.ahead,
                behind: s.behind,
            }),
            None,
        ),
        Some(Err(err)) => (None, Some(err.as_str())),
        None => (None, None),
    };
    ListItem {
        name: e.display_name(),
        key: e.info.key.to_string(),
        path: &e.info.path,
        branch: e.info.branch.as_deref(),
        head: e.info.head.as_deref(),
        is_main: e.info.is_main,
        is_bare: e.info.is_bare,
        is_detached: e.info.is_detached,
        locked: e.info.locked.as_deref(),
        prunable: e.info.prunable.as_deref(),
        purpose: &e.meta.purpose,
        state: e.meta.state,
        tags: &e.meta.tags,
        notes: &e.meta.notes,
        link: e.meta.link.as_deref(),
        pinned: e.meta.pinned,
        created_at: e.meta.created_at,
        updated_at: e.meta.updated_at,
        status,
        status_error,
        claude: run,
        pr: None,
        merged: e.meta.merged.as_ref(),
    }
}

/// PRs by branch, or empty (with a note on stderr) when they cannot be
/// fetched.
fn fetch_prs(ws: &Workspace) -> std::collections::HashMap<String, PullRequest> {
    if !review::has_remote(&ws.repo) {
        return std::collections::HashMap::new();
    }
    match github::load(&ws.repo.root) {
        Ok(prs) => github::by_branch(prs),
        Err(e) => {
            eprintln!("wt: note: pull requests unavailable: {e}");
            std::collections::HashMap::new()
        }
    }
}

/// `open · approved · checks passed`.
fn pr_summary(pr: &PullRequest) -> String {
    let mut parts = vec![pr.state.label()];
    if pr.state.is_open() {
        if let Some(review) = pr.review {
            parts.push(review.label());
        }
        if pr.checks != github::Checks::None {
            parts.push(pr.checks.label());
        }
    }
    parts.join(" · ")
}

const PURPOSE_WIDTH: usize = 48;

fn table_row(e: &Entry, status: &StatusResult, run: Option<&ClaudeRun>) -> [String; 7] {
    let (changes, sync) = match status {
        Some(Ok(s)) => (change_summary(s), sync_summary(s)),
        Some(Err(_)) => ("?".to_owned(), "-".to_owned()),
        None if e.info.prunable.is_some() => ("prunable".to_owned(), "-".to_owned()),
        None => ("-".to_owned(), "-".to_owned()),
    };
    let mut name = e.display_name();
    if e.meta.pinned {
        name.push_str(" [pinned]");
    }
    if e.info.locked.is_some() {
        name.push_str(" [locked]");
    }
    if let Some(run) = run {
        let _ = write!(name, " [claude {}]", run.state.label());
    }
    [
        e.meta.state.icon().to_owned(),
        e.meta.state.as_str().to_owned(),
        name,
        truncate(&e.meta.purpose, PURPOSE_WIDTH),
        changes,
        sync,
        tilde(&e.info.path),
    ]
}

/// `path` with the home directory abbreviated to `~` (display only).
fn tilde(path: &Path) -> String {
    let home = directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf());
    crate::ui::display_path(path, home.as_deref())
}

/// `clean`, or e.g. `+2 ~1 ?3 !1` (staged, modified, untracked, conflicted).
fn change_summary(s: &StatusSummary) -> String {
    if s.is_clean() {
        return "clean".to_owned();
    }
    let parts = [
        ('+', s.staged),
        ('~', s.modified),
        ('?', s.untracked),
        ('!', s.conflicted),
    ];
    parts
        .iter()
        .filter(|(_, n)| *n > 0)
        .map(|(sym, n)| format!("{sym}{n}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `↑A ↓B` relative to upstream, `=` when in sync, `-` without upstream.
fn sync_summary(s: &StatusSummary) -> String {
    match (
        s.upstream.as_ref(),
        s.ahead.unwrap_or(0),
        s.behind.unwrap_or(0),
    ) {
        (None, ..) => "-".to_owned(),
        (Some(_), 0, 0) => "=".to_owned(),
        (Some(_), a, 0) => format!("↑{a}"),
        (Some(_), 0, b) => format!("↓{b}"),
        (Some(_), a, b) => format!("↑{a} ↓{b}"),
    }
}

/// Truncate to `max` display columns, ending with `…` when shortened.
fn truncate(s: &str, max: usize) -> String {
    if s.width() <= max {
        return s.to_owned();
    }
    let (head, _) = s.unicode_truncate(max.saturating_sub(1));
    format!("{head}…")
}

/// Write rows as left-aligned columns separated by two spaces; the last
/// column is not padded.
fn write_table<const N: usize>(out: &mut dyn Write, rows: &[[String; N]]) -> io::Result<()> {
    let mut widths = [0usize; N];
    for row in rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.width());
        }
    }
    for row in rows {
        let mut line = String::new();
        for (i, cell) in row.iter().enumerate() {
            if i + 1 == N {
                line.push_str(cell);
            } else {
                line.push_str(cell);
                line.push_str(&" ".repeat(widths[i] - cell.width() + 2));
            }
        }
        writeln!(out, "{}", line.trim_end())?;
    }
    Ok(())
}

// ---------------------------------------------------------------- new

fn cmd_new(ctx: &Ctx, args: &NewArgs, out: &mut dyn Write) -> anyhow::Result<()> {
    let branch = args.branch.trim().to_owned();
    validate_branch_name(&branch).map_err(|reason| {
        crate::Error::Invalid(format!("invalid branch name '{branch}': {reason}"))
    })?;
    let ws = ctx.workspace()?;
    // Load first so a corrupt metadata file aborts before any side effect.
    let mut meta_file = ws.load_meta()?;
    let existing = ws.repo.list_worktrees()?;
    if let Some(w) = existing
        .iter()
        .find(|w| w.branch.as_deref() == Some(branch.as_str()))
    {
        bail!(
            "branch '{branch}' is already checked out at {}",
            w.path.display()
        );
    }
    let exists = ws.repo.branch_exists(&branch)?;
    if exists && args.base.is_some() {
        eprintln!("wt: note: branch '{branch}' exists; ignoring --base");
    }
    let path = match &args.path {
        Some(p) => path_clean::clean(ctx.cwd.join(p)),
        None => ws.worktree_path_for(&branch),
    };
    let req = NewWorktree {
        path,
        branch: branch.clone(),
        create_branch: !exists,
        base: if exists {
            None
        } else {
            args.base.clone().or_else(|| ws.default_base())
        },
    };
    let (key, path) = worker::create_and_locate(&ws.repo, &req)?;

    let now = timefmt::now();
    let mut meta = meta_file.get_or_default(&key);
    apply_fields(
        &mut meta,
        args.purpose.as_deref(),
        args.state,
        &args.tags,
        args.link.as_deref(),
    );
    meta_file.upsert(&key, meta, now);
    ws.save_meta(&meta_file)?;
    ctx.emit_path(&path, true, out)
}

/// Apply the metadata options shared by `wt new` and `wt set`. Tags are
/// added (de-duplicated); an empty link clears it.
fn apply_fields(
    meta: &mut WorktreeMeta,
    purpose: Option<&str>,
    state: Option<WorkState>,
    tags: &[String],
    link: Option<&str>,
) {
    if let Some(purpose) = purpose {
        purpose.trim().clone_into(&mut meta.purpose);
    }
    if let Some(state) = state {
        meta.state = state;
    }
    for tag in tags.iter().flat_map(|t| parse_tags(t)) {
        if !meta.tags.contains(&tag) {
            meta.tags.push(tag);
        }
    }
    if let Some(link) = link {
        meta.link = Some(link.trim().to_owned()).filter(|l| !l.is_empty());
    }
}

// ---------------------------------------------------------------- set

fn cmd_set(ctx: &Ctx, args: &SetArgs, out: &mut dyn Write) -> anyhow::Result<()> {
    let ws = ctx.workspace()?;
    let entry = ws.resolve_or_current(args.query.as_deref(), &ctx.cwd)?;
    let mut meta_file = ws.load_meta()?;
    let mut meta = meta_file.get_or_default(&entry.info.key);
    let before = meta.clone();

    if args.clear_tags {
        meta.tags.clear();
    }
    apply_fields(
        &mut meta,
        args.purpose.as_deref(),
        args.state,
        &args.tags,
        args.link.as_deref(),
    );
    if args.clear_link {
        meta.link = None;
    }
    if args.pin {
        meta.pinned = true;
    }
    if args.unpin {
        meta.pinned = false;
    }
    if let Some(notes) = &args.notes {
        meta.notes = if notes == "-" {
            read_stdin()?
        } else {
            notes.clone()
        };
    }

    let name = entry.display_name();
    if meta == before && meta_file.get(&entry.info.key).is_some() {
        writeln!(out, "{name}: nothing changed")?;
        return Ok(());
    }
    meta_file.upsert(&entry.info.key, meta, timefmt::now());
    ws.save_meta(&meta_file)?;
    writeln!(out, "Updated {name}")?;
    Ok(())
}

fn read_stdin() -> anyhow::Result<String> {
    let mut text = String::new();
    io::stdin()
        .read_to_string(&mut text)
        .context("cannot read notes from stdin")?;
    Ok(text.trim_end().to_owned())
}

// ---------------------------------------------------------------- show

fn cmd_show(ctx: &Ctx, query: Option<&str>, out: &mut dyn Write) -> anyhow::Result<()> {
    let ws = ctx.workspace()?;
    let entry = ws.resolve_or_current(query, &ctx.cwd)?;
    let live = entry.info.has_checkout();
    // The `gh` round trip runs alongside the local reads.
    let (pr, (status, commits, run)) = rayon::join(
        || match &entry.info.branch {
            Some(branch) if review::has_remote(&ws.repo) => {
                github::for_branch(&ws.repo.root, branch).unwrap_or_else(|e| {
                    eprintln!("wt: note: pull request unavailable: {e}");
                    None
                })
            }
            _ => None,
        },
        || {
            let status = live.then(|| ws.repo.status(&entry.info.path));
            let commits = if live {
                ws.repo
                    .recent_commits(&entry.info.path, ws.config.recent_commits.min(5))
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            (status, commits, claude_run(&ws, &entry.info.key))
        },
    );
    let text = render_show(
        &entry,
        status.as_ref(),
        pr.as_ref(),
        &commits,
        run.as_ref(),
        timefmt::now(),
    );
    out.write_all(text.as_bytes())?;
    Ok(())
}

fn render_show(
    e: &Entry,
    status: Option<&crate::Result<StatusSummary>>,
    pr: Option<&PullRequest>,
    commits: &[CommitInfo],
    run: Option<&ClaudeRun>,
    now: i64,
) -> String {
    let m = &e.meta;
    let mut s = String::new();
    let mut flags = Vec::new();
    if m.pinned {
        flags.push("pinned".to_owned());
    }
    if e.info.is_main {
        flags.push("main".to_owned());
    }
    if let Some(reason) = &e.info.locked {
        flags.push(if reason.is_empty() {
            "locked".into()
        } else {
            format!("locked: {reason}")
        });
    }
    if e.info.prunable.is_some() {
        flags.push("prunable".to_owned());
    }
    let flags = if flags.is_empty() {
        String::new()
    } else {
        format!("  [{}]", flags.join(", "))
    };
    let _ = writeln!(
        s,
        "{}  {} {}{flags}",
        e.display_name(),
        m.state.icon(),
        m.state
    );

    let mut field = |label: &str, value: &str| {
        if !value.is_empty() {
            let _ = writeln!(s, "  {label:<9}{value}");
        }
    };
    field("path", &e.info.path.display().to_string());
    let head = e
        .info
        .head
        .as_deref()
        .map_or("(none)", |h| h.get(..10).unwrap_or(h));
    let branch = e.info.branch.as_deref().unwrap_or("(detached)");
    field("branch", &format!("{branch} @ {head}"));
    field("key", &e.info.key.to_string());
    field("purpose", &m.purpose);
    field(
        "tags",
        &m.tags
            .iter()
            .map(|t| format!("#{t}"))
            .collect::<Vec<_>>()
            .join(" "),
    );
    field("link", m.link.as_deref().unwrap_or_default());
    let dates = [("created", m.created_at), ("updated", m.updated_at)]
        .iter()
        .filter_map(|(l, t)| t.map(|t| format!("{l} {}", timefmt::date(t))))
        .collect::<Vec<_>>()
        .join(", ");
    field("meta", &dates);
    let status_text = match status {
        Some(Ok(st)) => {
            let upstream = st
                .upstream
                .as_deref()
                .map_or_default(|u| format!(" ({u} {})", sync_summary(st)));
            format!("{}{upstream}", change_summary(st))
        }
        Some(Err(err)) => format!("unavailable: {err}"),
        None => "-".to_owned(),
    };
    field("status", &status_text);
    if let Some(pr) = pr {
        let _ = writeln!(
            s,
            "  {:<9}#{} {}  {}",
            "pr",
            pr.number,
            pr_summary(pr),
            pr.url
        );
        let _ = writeln!(s, "  {:<9}{}", "", pr.title);
        if let Some(state) = github::suggested_state(pr, m.state) {
            let _ = writeln!(
                s,
                "  {:<9}suggested state: {state} ({}) — wt set --state {state}",
                "",
                github::suggestion_reason(pr)
            );
        }
    }
    if let Some(merged) = &m.merged {
        let _ = writeln!(
            s,
            "  {:<9}into {} on {}",
            "merged",
            merged.into,
            timefmt::date(merged.at)
        );
    }

    if !commits.is_empty() {
        let _ = writeln!(s, "  commits");
        for c in commits {
            let age = timefmt::relative(now, c.timestamp);
            let _ = writeln!(s, "    {}  {age:>3}  {}", c.sha, c.subject);
        }
    }
    if let Some(run) = run {
        render_show_claude(&mut s, run, now);
    }
    if !m.notes.trim().is_empty() {
        let _ = writeln!(s, "  notes");
        for line in m.notes.lines() {
            let _ = writeln!(s, "    {line}");
        }
    }
    s
}

/// `  claude   done · 4m 12s · 7 turns · $0.43` plus prompt, activity or
/// result, indented.
fn render_show_claude(s: &mut String, run: &ClaudeRun, now: i64) {
    let mut facts = vec![run.state.label().to_owned()];
    facts.extend(run.summary_facts(now));
    let _ = writeln!(s, "  {:<9}{}", "claude", facts.join(" · "));
    let _ = writeln!(s, "    prompt: {}", run.prompt.trim());
    if run.is_running() {
        if let Some(activity) = &run.activity {
            let _ = writeln!(s, "    now: {activity}");
        }
    } else if let Some(result) = &run.result {
        for line in result.lines() {
            if line.trim().is_empty() {
                s.push('\n');
            } else {
                let _ = writeln!(s, "    {line}");
            }
        }
    }
    if run.permission_denials > 0 {
        let _ = writeln!(s, "    ({} tool calls denied)", run.permission_denials);
    }
    if let Some(id) = run.session_id.as_deref().filter(|_| !run.is_running()) {
        let _ = writeln!(s, "    resume: claude --resume {id}");
    }
}

// ---------------------------------------------------------------- diff

/// Stable JSON shape of `wt diff --json`.
#[derive(Debug, Serialize)]
struct DiffJson<'a> {
    worktree: &'a str,
    base: &'a str,
    entities: &'a [EntityDiff],
    files: &'a [ChangedFile],
    unavailable: Option<&'a str>,
}

fn cmd_diff(
    ctx: &Ctx,
    query: Option<&str>,
    base: Option<&str>,
    json: bool,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let ws = ctx.workspace()?;
    let entry = ws.resolve_or_current(query, &ctx.cwd)?;
    let name = entry.display_name();
    if !entry.info.has_checkout() {
        bail!("{name}: there is no checkout here");
    }
    // An unusable default base falls back to HEAD (as in the review view); a
    // ref the user typed must exist.
    if let Some(base) = base {
        let commit = format!("{base}^{{commit}}");
        if ws
            .repo
            .git
            .at(&entry.info.path)
            .try_run(["rev-parse", "--verify", "-q", &commit])?
            .is_none()
        {
            bail!("--base {base}: no such commit");
        }
    }
    let base = base.map(str::to_owned).or_else(|| ws.default_base());
    let diff = review::load(&ws.repo, &entry.info.path, base.as_deref())?;
    let summary = &diff.semantic;
    if json {
        let item = DiffJson {
            worktree: &name,
            base: &diff.base,
            entities: &summary.entities,
            files: &summary.files,
            unavailable: summary.unavailable.as_deref(),
        };
        writeln!(out, "{}", serde_json::to_string_pretty(&item)?)?;
    } else {
        out.write_all(render_diff(&name, &diff.base, summary).as_bytes())?;
    }
    Ok(())
}

/// `wt diff` as text: a headline, then the changes file by file.
fn render_diff(name: &str, base: &str, summary: &SemanticSummary) -> String {
    let mut s = String::new();
    if summary.is_empty() {
        let _ = writeln!(s, "{name}: no entity-level changes vs {base}");
    } else {
        let counts = summary.counts();
        let n = summary.entities.len();
        let changes: Vec<String> = [
            (counts.added, "+"),
            (counts.modified, "~"),
            (counts.deleted, "−"),
            (counts.moved, "→"),
        ]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, glyph)| format!("{glyph}{n}"))
        .collect();
        let mut detail = Vec::new();
        if !changes.is_empty() {
            detail.push(changes.join(" "));
        }
        if counts.cosmetic > 0 {
            detail.push(format!("{} cosmetic", counts.cosmetic));
        }
        let _ = write!(
            s,
            "{name}: {n} entit{} vs {base}",
            if n == 1 { "y" } else { "ies" }
        );
        if detail.is_empty() {
            s.push('\n');
        } else {
            let _ = writeln!(s, " ({})", detail.join(", "));
        }
        for group in summary.by_file() {
            let file = group.file;
            s.push_str(&file.path);
            if file.regions > 0 {
                let _ = write!(
                    s,
                    "  ~{} region{}",
                    file.regions,
                    if file.regions == 1 { "" } else { "s" }
                );
            }
            if let Some(label) = file.label() {
                let _ = write!(s, "  ({label})");
            }
            s.push('\n');
            for e in group.entities {
                let _ = write!(s, "  {} {} {}", e.glyph(), e.kind, e.name);
                if let Some(from) = &e.from {
                    let _ = write!(s, " from {from}");
                }
                if let Some(lines) = e.lines_label() {
                    let _ = write!(s, "  {lines}");
                }
                if e.cosmetic {
                    s.push_str("  (cosmetic)");
                }
                s.push('\n');
            }
        }
    }
    if let Some(unavailable) = &summary.unavailable {
        let _ = writeln!(s, "{unavailable}");
    }
    s
}

// ---------------------------------------------------------------- rm / prune

fn cmd_rm(
    ctx: &Ctx,
    query: &str,
    force: bool,
    delete_branch: bool,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let ws = ctx.workspace()?;
    let entries = ws.list_with_meta()?;
    let entry = crate::workspace::resolve_in(&entries, query, &ctx.cwd)?.clone();
    if entry.info.is_main {
        bail!("refusing to remove the main worktree");
    }
    let mut meta_file = ws.load_meta()?;
    let name = entry.display_name();
    let was_inside = crate::workspace::current_in(&entries, &ctx.cwd)
        .is_some_and(|cur| cur.info.key == entry.info.key);

    let run_dir = claude::run_dir(&ws.repo.common_dir, &entry.info.key);
    if claude::stop(&run_dir).context("cannot stop the Claude run in this worktree")? {
        writeln!(out, "Stopped the Claude run in {name}")?;
    }
    ws.repo.remove_worktree(&entry.info.path, force)?;
    if meta_file.remove(&entry.info.key).is_some() {
        ws.save_meta(&meta_file)?;
    }
    if let Err(e) = claude::discard(&run_dir) {
        eprintln!("wt: note: could not delete the Claude run record: {e}");
    }
    writeln!(out, "Removed {name} ({})", entry.info.path.display())?;
    if was_inside {
        // The shell's cwd no longer exists: move it to the main worktree.
        if let Some(main) = entries.iter().find(|e| e.info.is_main) {
            ctx.emit_path(&main.info.path, false, &mut io::sink())?;
        }
    }

    if delete_branch {
        match &entry.info.branch {
            Some(branch) => {
                ws.repo.delete_branch(branch, force).with_context(|| {
                    format!("worktree removed, but deleting branch '{branch}' failed")
                })?;
                writeln!(out, "Deleted branch {branch}")?;
            }
            None => eprintln!("wt: note: worktree was detached; no branch to delete"),
        }
    }
    Ok(())
}

fn cmd_prune(ctx: &Ctx, out: &mut dyn Write) -> anyhow::Result<()> {
    let ws = ctx.workspace()?;
    let mut meta_file = ws.load_meta()?;
    let (live, runs) = worker::prune_all(&ws.repo)?;
    let dropped = meta_file.retain_live(&live);
    if dropped > 0 {
        ws.save_meta(&meta_file)?;
    }
    let noun = if dropped == 1 { "entry" } else { "entries" };
    let runs = match runs {
        0 => String::new(),
        1 => " and 1 Claude run".to_owned(),
        n => format!(" and {n} Claude runs"),
    };
    writeln!(
        out,
        "Pruned stale worktrees; dropped {dropped} orphaned metadata {noun}{runs}"
    )?;
    Ok(())
}

// ---------------------------------------------------------------- merge

fn cmd_merge(ctx: &Ctx, args: &MergeArgs, out: &mut dyn Write) -> anyhow::Result<()> {
    let ws = ctx.workspace()?;
    let entries = ws.list_with_meta()?;
    let source = match &args.query {
        Some(q) => crate::workspace::resolve_in(&entries, q, &ctx.cwd)?,
        None => crate::workspace::current_in(&entries, &ctx.cwd)
            .context("not inside a worktree; name the worktree to merge")?,
    };
    let name = source.display_name();
    let Some(source_branch) = source.info.branch.clone() else {
        bail!("{name} is detached — there is no branch to merge");
    };
    let candidates = merge::targets(entries.iter().map(|e| &e.info), &source.info.key);
    let target = match &args.into {
        Some(q) => {
            let t = crate::workspace::resolve_in(&entries, q, &ctx.cwd)?;
            if !candidates.iter().any(|c| c.key == t.info.key) {
                bail!(
                    "cannot merge into {}: it must be another worktree with a branch checked out",
                    t.display_name()
                );
            }
            &t.info
        }
        None => merge::default_target(&candidates, ws.default_base().as_deref())
            .context("no other worktree to merge into; check out the target branch in one first")?,
    };
    let target_branch = target.branch.clone().unwrap_or_default();
    for (key, who) in [(&source.info.key, &name), (&target.key, &target_branch)] {
        if claude_run(&ws, key).is_some_and(|r| r.is_running()) {
            bail!("Claude is still working in {who}; wait for it or stop it first");
        }
    }
    let run = claude_run(&ws, &source.info.key);
    let subject = args.message.clone().unwrap_or_else(|| {
        merge::subject(
            &source.meta,
            run.as_ref().map(|r| r.prompt.as_str()),
            &source_branch,
        )
    });
    let style = args.style.unwrap_or(ws.config.merge_style);
    let req = MergeRequest {
        source_path: source.info.path.clone(),
        source_branch: source_branch.clone(),
        target_path: target.path.clone(),
        target_branch: target_branch.clone(),
        style,
        commit_first: args.commit.then(|| subject.clone()),
        message: merge::commit_message(style, &source_branch, &subject),
    };
    // An explicit message is used as given.
    let writer = if args.message.is_some() {
        Writer::default()
    } else {
        Writer::new(&ws.config)
    };
    let outcome = merge::merge(&ws.repo, &req, &writer).map_err(|e| match &e {
        merge::MergeError::SourceDirty { branch } => {
            anyhow::anyhow!("{branch} has uncommitted changes; pass --commit to commit them first")
        }
        _ => anyhow::anyhow!("{e}"),
    })?;

    let now = timefmt::now();
    let mut meta_file = ws.load_meta()?;
    let mut meta = meta_file.get_or_default(&source.info.key);
    let finished = merge::mark_merged(
        &mut meta,
        source.info.is_main,
        &target_branch,
        &outcome,
        now,
    );
    meta_file.upsert(&source.info.key, meta, now);
    ws.save_meta(&meta_file)?;
    // The run's work has landed: it no longer waits for review.
    if run.as_ref().is_some_and(|r| r.state.is_finished()) {
        let _ = claude::discard(&claude::run_dir(&ws.repo.common_dir, &source.info.key));
    }

    for note in &outcome.notes {
        writeln!(out, "Note: {note}")?;
    }
    if outcome.committed && !writer.commit.is_empty() && outcome.notes.is_empty() {
        writeln!(
            out,
            "Committed the uncommitted changes in {name} (message written by Claude)"
        )?;
    } else if outcome.committed {
        writeln!(
            out,
            "Committed the uncommitted changes in {name}: {subject}"
        )?;
    }
    let n = outcome.commits;
    writeln!(
        out,
        "Merged {source_branch} into {target_branch} ({n} commit{}, {})",
        if n == 1 { "" } else { "s" },
        req.style
    )?;
    if finished {
        writeln!(
            out,
            "{name} is now done; `wt clean` removes it with its branch"
        )?;
    }
    Ok(())
}

// ---------------------------------------------------------------- clean

fn cmd_push(ctx: &Ctx, query: Option<&str>, out: &mut dyn Write) -> anyhow::Result<()> {
    let ws = ctx.workspace()?;
    let entry = ws.resolve_or_current(query, &ctx.cwd)?;
    let name = entry.display_name();
    if !entry.info.has_checkout() {
        bail!("{name}: there is no checkout here");
    }
    if claude_run(&ws, &entry.info.key).is_some_and(|r| r.is_running()) {
        bail!("Claude is still working in {name}; wait for it or stop it first");
    }
    let summary =
        sync::run(&ws.repo, &entry.info.path, &SyncOp::Push).map_err(anyhow::Error::msg)?;
    writeln!(out, "{name}: {summary}")?;
    Ok(())
}

fn cmd_clean(ctx: &Ctx, dry_run: bool, out: &mut dyn Write) -> anyhow::Result<()> {
    let ws = ctx.workspace()?;
    let entries = ws.list_with_meta()?;
    // The `gh` round trip runs alongside the local scan.
    let (prs, scan): (_, Vec<(Option<bool>, bool)>) = rayon::join(
        || fetch_prs(&ws),
        || {
            entries
                .par_iter()
                .map(|e| {
                    let dirty = e
                        .info
                        .has_checkout()
                        .then(|| ws.repo.status(&e.info.path).ok().map(|s| !s.is_clean()))
                        .flatten();
                    let busy = claude_run(&ws, &e.info.key).is_some_and(|r| r.is_running());
                    (dirty, busy)
                })
                .collect()
        },
    );
    let mut targets = Vec::new();
    for (e, (dirty, busy)) in entries.iter().zip(scan) {
        let pr = e.info.branch.as_ref().and_then(|b| prs.get(b));
        match merge::cleanable(&e.info, &e.meta, pr, dirty, busy) {
            None => {}
            Some(Err(why)) => writeln!(out, "keep         {}  ({why})", e.display_name())?,
            Some(Ok(target)) => targets.push(target),
        }
    }
    if targets.is_empty() {
        writeln!(out, "No merged worktrees to clean up")?;
        return Ok(());
    }
    let verb = if dry_run { "would remove" } else { "remove" };
    for t in &targets {
        writeln!(out, "{verb:<13}{}  ({})", t.branch, t.reason)?;
    }
    if dry_run {
        return Ok(());
    }
    let mut meta_file = ws.load_meta()?;
    let current = crate::workspace::current_in(&entries, &ctx.cwd).map(|e| &e.info.key);
    let mut removed = 0;
    let mut failures = 0;
    let mut left_cwd = false;
    for t in &targets {
        match merge::clean(&ws.repo, t) {
            Ok(()) => {
                meta_file.remove(&t.key);
                removed += 1;
                left_cwd |= current == Some(&t.key);
            }
            Err(e) => {
                eprintln!("wt: kept {}: {e}", t.branch);
                failures += 1;
            }
        }
    }
    if removed > 0 {
        ws.save_meta(&meta_file)?;
    }
    writeln!(
        out,
        "Removed {removed} merged worktree{} and branch{}",
        if removed == 1 { "" } else { "s" },
        if removed == 1 { "" } else { "es" }
    )?;
    if left_cwd {
        // The shell's cwd no longer exists: move it to the main worktree.
        if let Some(main) = entries.iter().find(|e| e.info.is_main) {
            ctx.emit_path(&main.info.path, false, &mut io::sink())?;
        }
    }
    if failures > 0 {
        bail!("{failures} merged worktree(s) could not be removed");
    }
    Ok(())
}

// ---------------------------------------------------------------- config

fn cmd_config(ctx: &Ctx, path: bool, default: bool, out: &mut dyn Write) -> anyhow::Result<()> {
    if default {
        out.write_all(Config::default_toml().as_bytes())?;
        return Ok(());
    }
    let file = ctx.config_file();
    if path {
        let file = file.context("cannot determine the configuration directory")?;
        writeln!(out, "{}", file.display())?;
        return Ok(());
    }
    let config = ctx.config()?;
    match &file {
        Some(f) if f.exists() => writeln!(out, "# {}", f.display())?,
        Some(f) => writeln!(out, "# {} (not present; using defaults)", f.display())?,
        None => writeln!(out, "# no configuration directory; using defaults")?,
    }
    out.write_all(toml::to_string_pretty(&config)?.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn global_flags_work_after_subcommand() {
        let cli = Cli::try_parse_from(["wt", "go", "x", "-C", "/tmp", "--cd-file", "/f"]).unwrap();
        assert_eq!(cli.dir.as_deref(), Some(Path::new("/tmp")));
        assert_eq!(cli.cd_file.as_deref(), Some(Path::new("/f")));
        assert!(matches!(cli.command, Some(Command::Go { ref query }) if query == "x"));
    }

    #[test]
    fn no_subcommand_means_tui() {
        let cli = Cli::try_parse_from(["wt", "--cd-file", "/f"]).unwrap();
        assert!(cli.command.is_none());
    }

    #[test]
    fn set_flag_conflicts() {
        assert!(Cli::try_parse_from(["wt", "set", "--pin", "--unpin"]).is_err());
        assert!(Cli::try_parse_from(["wt", "set", "--link", "u", "--clear-link"]).is_err());
        assert!(Cli::try_parse_from(["wt", "config", "--path", "--default"]).is_err());
    }

    #[test]
    fn repeatable_tags() {
        let cli = Cli::try_parse_from(["wt", "new", "b", "-t", "a", "--tag", "b,c"]).unwrap();
        let Some(Command::New(args)) = cli.command else {
            panic!()
        };
        assert_eq!(args.tags, ["a", "b,c"]);
    }

    #[test]
    fn change_and_sync_summaries() {
        let mut s = StatusSummary::default();
        assert_eq!(change_summary(&s), "clean");
        assert_eq!(sync_summary(&s), "-");
        s.staged = 2;
        s.untracked = 3;
        assert_eq!(change_summary(&s), "+2 ?3");
        s.upstream = Some("origin/x".into());
        s.ahead = Some(0);
        s.behind = Some(0);
        assert_eq!(sync_summary(&s), "=");
        s.ahead = Some(1);
        assert_eq!(sync_summary(&s), "↑1");
        s.behind = Some(4);
        assert_eq!(sync_summary(&s), "↑1 ↓4");
        s.ahead = Some(0);
        assert_eq!(sync_summary(&s), "↓4");
    }

    #[test]
    fn truncate_by_width() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("abcdefghij", 5), "abcd…");
        assert_eq!(truncate("日本語テキスト", 7), "日本語…");
    }

    #[test]
    fn table_alignment() {
        let rows = vec![
            ["a".to_owned(), "x".to_owned(), "end".to_owned()],
            ["日本".to_owned(), "yy".to_owned(), "z".to_owned()],
        ];
        let mut buf = Vec::new();
        write_table(&mut buf, &rows).unwrap();
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "a     x   end\n日本  yy  z\n"
        );
    }

    #[test]
    fn error_chain_dedupes() {
        let inner = io::Error::new(io::ErrorKind::NotFound, "gone");
        let err = anyhow::Error::new(crate::Error::io("/x", inner)).context("loading");
        assert_eq!(error_chain(&err), "loading: I/O error on /x: gone");
    }

    #[test]
    fn broken_pipe_detection() {
        let err = anyhow::Error::new(io::Error::from(io::ErrorKind::BrokenPipe));
        assert!(is_broken_pipe(&err));
        assert!(!is_broken_pipe(&anyhow::anyhow!("x")));
    }
}

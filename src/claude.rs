//! Headless Claude Code runs, one per worktree.
//!
//! A run is `claude -p --output-format stream-json --verbose` started in the
//! worktree, **detached** from `wt` (own process group, output to files), so
//! it keeps working after the TUI exits or the user `cd`s away. Everything
//! about a run lives in its run directory under the common git dir — like
//! the metadata, shared by all worktrees and never committed:
//!
//! ```text
//! $GIT_COMMON_DIR/wt/runs/main/            the main worktree
//! $GIT_COMMON_DIR/wt/runs/linked/<name>/   a linked worktree (admin name)
//!     run.json      prompt, start time, pid, cwd (written by wt)
//!     prompt.txt    the prompt, fed to claude on stdin
//!     stream.jsonl  claude's stdout (stream-json events)
//!     stderr.log    claude's stderr
//!     exit          exit status, written by the wrapper when claude exits
//!     stopped       marker written by wt right before it stops the run
//! ```
//!
//! The state of a run is derived from those files only (see [`read`]), so the
//! TUI, `wt show` and a second `wt` instance all agree, and a run started by a
//! previous TUI session is picked up again.

use std::fs::{self, File};
use std::io::{self, ErrorKind, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};
use crate::model::WorktreeKey;
use crate::{fsutil, timefmt};

/// Arguments `wt` appends to the configured command for a headless run.
/// The prompt itself is passed on stdin, so it can never be mistaken for an
/// option and may span several lines.
pub const RUN_ARGS: [&str; 4] = ["-p", "--output-format", "stream-json", "--verbose"];

/// Program run when the configured command is blank.
pub const DEFAULT_PROGRAM: &str = "claude";

const RECORD_FILE: &str = "run.json";
const PROMPT_FILE: &str = "prompt.txt";
const STREAM_FILE: &str = "stream.jsonl";
const STDERR_FILE: &str = "stderr.log";
const EXIT_FILE: &str = "exit";
const STOPPED_FILE: &str = "stopped";

/// Environment variable carrying the configured notify command into the
/// wrapper (see [`WRAPPER`]); unset when none is configured.
pub const NOTIFY_ENV: &str = "WT_NOTIFY_COMMAND";

/// `sh -c` wrapper: run claude (`"$@"`), then record its exit status
/// atomically in `$1/exit`, then run `$WT_NOTIFY_COMMAND` (if set) with
/// `WT_WORKTREE` and `WT_EXIT_CODE` in its environment. The notify command
/// runs after the exit file is written, so a slow or failing notifier never
/// delays or changes the recorded outcome. `$0` is only a process name.
const WRAPPER: &str = r#"d=$1; shift
"$@"
s=$?
printf '%s\n' "$s" > "$d/exit.tmp" && mv -f "$d/exit.tmp" "$d/exit"
if [ -n "$WT_NOTIFY_COMMAND" ]; then
  WT_WORKTREE=$PWD WT_EXIT_CODE=$s sh -c "$WT_NOTIFY_COMMAND" </dev/null >/dev/null 2>&1
fi"#;

/// First tail window scanned in `stream.jsonl`; grown ×4 (up to
/// [`TAIL_MAX`]) while it contains no complete event — single events (tool
/// results with whole files) can be large.
const TAIL_START: u64 = 256 * 1024;
const TAIL_MAX: u64 = 16 * 1024 * 1024;
/// Bytes of `stderr.log` scanned for an error message.
const STDERR_TAIL: u64 = 8 * 1024;
/// Non-empty stderr lines kept as the error of a failed run.
const STDERR_LINES: usize = 3;
/// Longest single-line activity description stored.
const ACTIVITY_MAX_CHARS: usize = 200;

/// Lifecycle of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RunState {
    /// The process is alive (or was just started).
    Running,
    /// Claude exited with status 0 and reported success.
    Succeeded,
    /// Claude exited non-zero or reported an error.
    Failed,
    /// Stopped from `wt`.
    Stopped,
    /// The process is gone without recording an exit status (killed,
    /// machine rebooted, …).
    Interrupted,
}

impl RunState {
    /// Short lowercase label, e.g. `"done"`.
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "done",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Interrupted => "interrupted",
        }
    }

    /// Whether the run has ended (any state but `Running`).
    pub fn is_finished(self) -> bool {
        self != Self::Running
    }
}

/// Everything known about the latest run of one worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClaudeRun {
    pub prompt: String,
    /// Unix seconds.
    pub started_at: i64,
    /// Process (group) id of the wrapper shell; `None` while starting.
    pub pid: Option<u32>,
    /// Session continued by this run (`--resume <id>`), if any; `None` for
    /// a run that continued the latest session (`--continue`).
    pub resumed: Option<String>,
    pub state: RunState,
    /// Exit status of claude, once recorded.
    pub exit_code: Option<i32>,
    /// Unix seconds when the run ended (exit / stop recorded).
    pub finished_at: Option<i64>,
    /// Claude session id (for `claude --resume`).
    pub session_id: Option<String>,
    /// What claude did last, one line: `Edit src/main.rs`, `Bash cargo test`,
    /// or the first line of its latest text.
    pub activity: Option<String>,
    /// Final answer, or a description of the failure.
    pub result: Option<String>,
    pub turns: Option<u32>,
    /// Total cost in millionths of a USD.
    pub cost_micros: Option<u64>,
    pub duration_ms: Option<u64>,
    /// Tool calls refused because they needed permission.
    pub permission_denials: u32,
}

impl ClaudeRun {
    pub fn is_running(&self) -> bool {
        self.state == RunState::Running
    }

    /// `$0.43`-style cost, rounded to cents.
    pub fn cost_display(&self) -> Option<String> {
        self.cost_micros.map(|micros| {
            let cents = micros.saturating_add(5_000) / 10_000;
            format!("${}.{:02}", cents / 100, cents % 100)
        })
    }

    /// Seconds the run took (or has taken so far, as of `now`).
    pub fn elapsed_secs(&self, now: i64) -> i64 {
        self.finished_at
            .unwrap_or(now)
            .saturating_sub(self.started_at)
            .max(0)
    }

    /// `["4m 12s", "7 turns", "$0.43"]`: elapsed time (as of `now`), then
    /// turns and cost where known.
    pub fn summary_facts(&self, now: i64) -> Vec<String> {
        let mut facts = vec![timefmt::duration(self.elapsed_secs(now))];
        facts.extend(self.turns.map(|t| match t {
            1 => "1 turn".to_owned(),
            n => format!("{n} turns"),
        }));
        facts.extend(self.cost_display());
        facts
    }

    fn from_parts(
        record: RunRecord,
        state: RunState,
        exit_code: Option<i32>,
        finished_at: Option<i64>,
        stream: StreamInfo,
    ) -> Self {
        let result = stream.result.unwrap_or_default();
        Self {
            prompt: record.prompt,
            started_at: record.started_at,
            pid: record.pid,
            resumed: record.resumed,
            state,
            exit_code,
            finished_at,
            session_id: stream.session_id,
            activity: stream.activity,
            result: result.text,
            turns: result.turns,
            cost_micros: result.cost_micros,
            duration_ms: result.duration_ms,
            permission_denials: result.denials,
        }
    }
}

/// What `wt` records in `run.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RunRecord {
    prompt: String,
    started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cwd: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resumed: Option<String>,
}

/// `<common_dir>/wt/runs`.
pub fn runs_dir(common_dir: &Path) -> PathBuf {
    common_dir.join("wt").join("runs")
}

/// Run directory of `key` (see the module docs). Main and linked worktrees
/// live in separate subtrees so no admin name can collide with the main one.
pub fn run_dir(common_dir: &Path, key: &WorktreeKey) -> PathBuf {
    let runs = runs_dir(common_dir);
    match key {
        WorktreeKey::Main => runs.join("main"),
        WorktreeKey::Linked(name) => runs.join("linked").join(name),
    }
}

/// A Claude Code session to continue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resume {
    /// A known session (`--resume <id>`), e.g. the previous run's.
    Id(String),
    /// The most recent session in the working directory (`--continue`),
    /// whoever started it; see [`has_session`].
    Latest,
}

/// argv of a headless run: `command` + optional resume flags + [`RUN_ARGS`].
pub fn run_argv(command: &[String], resume: Option<&Resume>) -> Vec<String> {
    let mut argv = interactive_argv(command, resume);
    argv.extend(RUN_ARGS.iter().map(|s| (*s).to_owned()));
    argv
}

/// argv of an interactive session: `command` (see
/// [`crate::config::Config::claude_argv`]) + `--resume <id>` or
/// `--continue` per `resume`.
pub fn interactive_argv(command: &[String], resume: Option<&Resume>) -> Vec<String> {
    let mut argv = command.to_vec();
    match resume {
        Some(Resume::Id(id)) => argv.extend(["--resume".to_owned(), id.clone()]),
        Some(Resume::Latest) => argv.push("--continue".to_owned()),
        None => {}
    }
    argv
}

/// Whether Claude Code has a saved session for `dir`, i.e. whether
/// `claude --continue` there has something to continue. Started by `wt` or
/// not, sessions are stored under `$CLAUDE_CONFIG_DIR` (default
/// `~/.claude`).
pub fn has_session(dir: &Path) -> bool {
    let config_dir = std::env::var_os("CLAUDE_CONFIG_DIR").map_or_else(
        || PathBuf::from(shellexpand::tilde("~/.claude").as_ref()),
        PathBuf::from,
    );
    has_session_in(&config_dir, dir)
}

/// [`has_session`] against an explicit Claude config directory. Claude Code
/// keeps one `<session id>.jsonl` per session in `projects/<folder>`, the
/// folder being the canonical path with every non-alphanumeric character
/// replaced by `-`.
fn has_session_in(config_dir: &Path, dir: &Path) -> bool {
    // Claude names the folder after its real working directory, so
    // symlinks (macOS `/tmp` → `/private/tmp`) must be resolved first.
    let dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let folder: String = dir
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    fs::read_dir(config_dir.join("projects").join(folder)).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|e| e.path().extension().is_some_and(|ext| ext == "jsonl"))
    })
}

// ------------------------------------------------------------------ read

/// Read the run in `dir`; `Ok(None)` if there is none.
pub fn read(dir: &Path) -> Result<Option<ClaudeRun>> {
    read_with(dir, |pid| wrapper_alive(pid, dir))
}

/// [`read`] with an explicit liveness check (for tests).
pub fn read_with(dir: &Path, alive: impl Fn(u32) -> bool) -> Result<Option<ClaudeRun>> {
    let record_path = dir.join(RECORD_FILE);
    let Some(text) = read_optional(&record_path)? else {
        return Ok(None);
    };
    let record: RunRecord = serde_json::from_str(&text)
        .map_err(|e| Error::Invalid(format!("cannot parse {}: {e}", record_path.display())))?;

    let exit_path = dir.join(EXIT_FILE);
    let exit_code = read_optional(&exit_path)?.and_then(|s| s.trim().parse::<i32>().ok());
    let stopped_path = dir.join(STOPPED_FILE);
    let stream_path = dir.join(STREAM_FILE);
    let stream =
        scan_stream(&stream_path, record.cwd.as_deref()).map_err(|e| Error::io(&stream_path, e))?;

    let (state, finished_at) = if stopped_path.exists() {
        (RunState::Stopped, mtime(&stopped_path))
    } else if let Some(code) = exit_code {
        let is_error = stream.result.as_ref().is_some_and(|r| r.is_error);
        let state = if code != 0 || is_error {
            RunState::Failed
        } else {
            RunState::Succeeded
        };
        (state, mtime(&exit_path))
    } else if record.pid.is_none_or(&alive) {
        // `pid == None`: wt is still starting it.
        (RunState::Running, None)
    } else {
        (RunState::Interrupted, None)
    };

    let mut run = ClaudeRun::from_parts(record, state, exit_code, finished_at, stream);
    if run.state == RunState::Failed && run.result.as_deref().is_none_or(str::is_empty) {
        run.result = stderr_summary(&dir.join(STDERR_FILE))
            .or_else(|| exit_code.map(|code| format!("claude exited with status {code}")));
    }
    Ok(Some(run))
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io(path, e)),
    }
}

/// Modification time of `path` in unix seconds.
fn mtime(path: &Path) -> Option<i64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    jiff::Timestamp::try_from(modified)
        .ok()
        .map(jiff::Timestamp::as_second)
}

/// The last few non-empty lines of a stderr log.
fn stderr_summary(path: &Path) -> Option<String> {
    let text = read_tail(path, STDERR_TAIL).ok()?;
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    let keep = &lines[lines.len().saturating_sub(STDERR_LINES)..];
    (!keep.is_empty()).then(|| keep.join("\n"))
}

/// The last `max` bytes of `path` (lossily decoded), dropping the first,
/// partial line when the file is longer. A missing file reads as empty.
fn read_tail(path: &Path, max: u64) -> io::Result<String> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(String::new()),
        Err(e) => return Err(e),
    };
    let len = file.metadata()?.len();
    let start = len.saturating_sub(max);
    file.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    file.take(len - start).read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    if start == 0 {
        return Ok(text.into_owned());
    }
    Ok(text
        .split_once('\n')
        .map(|(_, rest)| rest.to_owned())
        .unwrap_or_default())
}

/// Facts gathered from the stream-json events.
#[derive(Debug, Default, PartialEq, Eq)]
struct StreamInfo {
    /// At least one event parsed.
    seen: bool,
    session_id: Option<String>,
    activity: Option<String>,
    result: Option<ResultInfo>,
}

/// The final `{"type":"result"}` event.
#[derive(Debug, Default, PartialEq, Eq)]
struct ResultInfo {
    is_error: bool,
    text: Option<String>,
    turns: Option<u32>,
    cost_micros: Option<u64>,
    duration_ms: Option<u64>,
    denials: u32,
}

/// Scan the tail of the stream file, growing the window while it holds no
/// complete event.
fn scan_stream(path: &Path, cwd: Option<&Path>) -> io::Result<StreamInfo> {
    let len = match fs::metadata(path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(StreamInfo::default()),
        Err(e) => return Err(e),
    };
    let mut window = TAIL_START;
    loop {
        let info = parse_stream(&read_tail(path, window)?, cwd);
        if info.seen || window >= len || window >= TAIL_MAX {
            return Ok(info);
        }
        window = window.saturating_mul(4);
    }
}

/// Fold stream-json lines (oldest first) into a [`StreamInfo`]. Lines that
/// are not JSON (e.g. a half-written last line) are skipped.
fn parse_stream(text: &str, cwd: Option<&Path>) -> StreamInfo {
    let mut info = StreamInfo::default();
    for line in text.lines() {
        let Ok(event) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        info.seen = true;
        if let Some(id) = event.get("session_id").and_then(Value::as_str) {
            info.session_id = Some(id.to_owned());
        }
        match event.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                if let Some(activity) = assistant_activity(&event, cwd) {
                    info.activity = Some(activity);
                }
            }
            Some("result") => info.result = Some(result_info(&event)),
            _ => {}
        }
    }
    info
}

/// The last tool call or text of an assistant message, one line.
fn assistant_activity(event: &Value, cwd: Option<&Path>) -> Option<String> {
    let blocks = event.pointer("/message/content")?.as_array()?;
    blocks
        .iter()
        .rev()
        .find_map(|block| match block.get("type").and_then(Value::as_str)? {
            "tool_use" => {
                let name = block.get("name").and_then(Value::as_str)?;
                Some(describe_tool(name, block.get("input"), cwd))
            }
            "text" => {
                let text = block.get("text").and_then(Value::as_str)?;
                let line = first_line(text);
                (!line.is_empty()).then_some(line)
            }
            _ => None,
        })
}

/// `Edit src/a.rs`, `Bash cargo test`, … — the tool name plus its most
/// telling argument (paths relative to the worktree).
fn describe_tool(name: &str, input: Option<&Value>, cwd: Option<&Path>) -> String {
    const ARG_KEYS: [&str; 9] = [
        "file_path",
        "notebook_path",
        "path",
        "command",
        "pattern",
        "url",
        "query",
        "description",
        "prompt",
    ];
    let arg = input.and_then(|input| {
        ARG_KEYS
            .iter()
            .find_map(|k| input.get(*k).and_then(Value::as_str))
    });
    match arg.map(|a| first_line(relative_to(a, cwd))) {
        Some(arg) if !arg.is_empty() => format!("{name} {arg}"),
        _ => name.to_owned(),
    }
}

fn relative_to<'a>(arg: &'a str, cwd: Option<&Path>) -> &'a str {
    cwd.and_then(|cwd| Path::new(arg).strip_prefix(cwd).ok())
        .and_then(Path::to_str)
        .filter(|rel| !rel.is_empty())
        .unwrap_or(arg)
}

/// First non-blank line of `text`, trimmed and capped in length.
pub fn first_line(text: &str) -> String {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty());
    line.unwrap_or_default()
        .chars()
        .take(ACTIVITY_MAX_CHARS)
        .collect()
}

fn result_info(event: &Value) -> ResultInfo {
    let num = |key: &str| event.get(key).and_then(Value::as_u64);
    let subtype = event.get("subtype").and_then(Value::as_str);
    let is_error = event
        .get("is_error")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| subtype.is_some_and(|s| s != "success"));
    let text = event
        .get("result")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            // Error results (max turns, budget, …) may carry no text.
            subtype
                .filter(|s| *s != "success")
                .map(|s| s.replace('_', " "))
        });
    ResultInfo {
        is_error,
        text,
        turns: num("num_turns").and_then(|n| u32::try_from(n).ok()),
        cost_micros: event
            .get("total_cost_usd")
            .and_then(Value::as_f64)
            .and_then(usd_to_micros),
        duration_ms: num("duration_ms"),
        denials: event
            .get("permission_denials")
            .and_then(Value::as_array)
            .map_or(0, |a| u32::try_from(a.len()).unwrap_or(u32::MAX)),
    }
}

#[allow(
    clippy::cast_sign_loss,
    reason = "guarded: finite and non-negative before the cast"
)]
fn usd_to_micros(usd: f64) -> Option<u64> {
    (usd.is_finite() && usd >= 0.0).then(|| (usd * 1_000_000.0).round() as u64)
}

// ------------------------------------------------------------- lifecycle

/// What to start.
#[derive(Debug, Clone, Copy)]
pub struct StartRequest<'a> {
    /// Directory claude runs in.
    pub worktree: &'a Path,
    pub prompt: &'a str,
    /// Session to continue, if any.
    pub resume: Option<&'a Resume>,
    /// Configured command (program + arguments), see [`run_argv`].
    pub command: &'a [String],
    /// Shell command to run when the run ends ([`NOTIFY_ENV`]), if any.
    pub notify: Option<&'a str>,
    /// Unix seconds.
    pub now: i64,
}

/// Start a run in `dir`, replacing any previous (finished) run there.
/// Refuses while a run is still in progress. Returns the run and the child
/// (the wrapper shell) so the caller can wait for — and reap — it.
pub fn start(dir: &Path, req: &StartRequest<'_>) -> Result<(ClaudeRun, Child)> {
    if req.prompt.trim().is_empty() {
        return Err(Error::Invalid("the prompt is empty".to_owned()));
    }
    if read(dir)?.is_some_and(|run| run.is_running()) {
        return Err(Error::Invalid(
            "a Claude run is already in progress here".to_owned(),
        ));
    }
    remove_dir(dir)?;
    fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
    let prompt_path = dir.join(PROMPT_FILE);
    fs::write(&prompt_path, req.prompt).map_err(|e| Error::io(&prompt_path, e))?;

    // Recorded before spawning (pid unknown yet) so the run is visible at
    // once; then again with the pid.
    let mut record = RunRecord {
        prompt: req.prompt.to_owned(),
        started_at: req.now,
        pid: None,
        cwd: Some(req.worktree.to_path_buf()),
        resumed: match req.resume {
            Some(Resume::Id(id)) => Some(id.clone()),
            Some(Resume::Latest) | None => None,
        },
    };
    write_record(dir, &record)?;

    let child = match spawn(dir, req) {
        Ok(child) => child,
        Err(e) => {
            // Leave nothing behind that would look like a running run.
            let _ = remove_dir(dir);
            return Err(e);
        }
    };
    record.pid = Some(child.id());
    write_record(dir, &record)?;
    let run = ClaudeRun::from_parts(record, RunState::Running, None, None, StreamInfo::default());
    Ok((run, child))
}

fn spawn(dir: &Path, req: &StartRequest<'_>) -> Result<Child> {
    let open = |name: &str, create: bool| {
        let path = dir.join(name);
        let file = if create {
            File::create(&path)
        } else {
            File::open(&path)
        };
        file.map_err(|e| Error::io(path, e))
    };
    let argv = run_argv(req.command, req.resume);
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(WRAPPER)
        .arg("wt-claude")
        .arg(dir)
        .args(&argv)
        .current_dir(req.worktree)
        .stdin(Stdio::from(open(PROMPT_FILE, false)?))
        .stdout(Stdio::from(open(STREAM_FILE, true)?))
        .stderr(Stdio::from(open(STDERR_FILE, true)?));
    match req.notify {
        Some(notify) => cmd.env(NOTIFY_ENV, notify),
        None => cmd.env_remove(NOTIFY_ENV),
    };
    detach(&mut cmd);
    cmd.spawn()
        .map_err(|e| Error::Invalid(format!("cannot start claude via sh: {e}")))
}

/// Put the run in its own process group: terminal signals (Ctrl-C in the
/// shell later on) never reach it, and [`stop`] can signal claude together
/// with everything it spawned.
#[cfg(unix)]
fn detach(cmd: &mut Command) {
    use std::os::unix::process::CommandExt as _;
    cmd.process_group(0);
}

#[cfg(not(unix))]
fn detach(_cmd: &mut Command) {}

fn write_record(dir: &Path, record: &RunRecord) -> Result<()> {
    let body = serde_json::to_vec_pretty(record)
        .map_err(|e| Error::Invalid(format!("cannot serialize run record: {e}")))?;
    fsutil::write_atomic(dir, &dir.join(RECORD_FILE), &body)
}

/// Stop the run in `dir` if it is in progress: record the stop, then
/// SIGTERM its process group. Returns whether there was a run to stop; a
/// missing or unreadable run counts as none.
pub fn stop(dir: &Path) -> Result<bool> {
    let Some(run) = read(dir).ok().flatten().filter(ClaudeRun::is_running) else {
        return Ok(false);
    };
    let marker = dir.join(STOPPED_FILE);
    fs::write(&marker, b"").map_err(|e| Error::io(&marker, e))?;
    if let Some(pid) = run.pid {
        terminate_group(pid, dir)?;
    }
    Ok(true)
}

/// SIGTERM the process group led by `pid` — only if `pid` still is the
/// wrapper of the run in `dir` (never a recycled pid, never pid 0/1, which
/// `kill` would treat as "own group" / "every process").
#[cfg(unix)]
fn terminate_group(pid: u32, dir: &Path) -> Result<()> {
    if !wrapper_alive(pid, dir) {
        return Ok(());
    }
    let out = Command::new("kill")
        .args(["-s", "TERM", "--", &format!("-{pid}")])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Error::Invalid(format!("cannot run kill: {e}")))?;
    if out.status.success() || !wrapper_alive(pid, dir) {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "kill failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

#[cfg(not(unix))]
fn terminate_group(_pid: u32, _dir: &Path) -> Result<()> {
    Err(Error::Invalid(
        "stopping runs is only supported on Unix".to_owned(),
    ))
}

/// Whether process `pid` is alive *and* is the wrapper shell of the run in
/// `dir` (its command line, as shown by `ps`, contains the run directory).
/// This guards against pids recycled after the run ended or a reboot.
#[cfg(unix)]
fn wrapper_alive(pid: u32, dir: &Path) -> bool {
    if pid <= 1 {
        return false;
    }
    let Ok(out) = Command::new("ps")
        .args(["-ww", "-o", "command=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    out.status.success() && String::from_utf8_lossy(&out.stdout).contains(&*dir.to_string_lossy())
}

/// Off Unix there is no liveness check: assume the run ended.
#[cfg(not(unix))]
fn wrapper_alive(_pid: u32, _dir: &Path) -> bool {
    false
}

/// Stop the run in `dir` if it is in progress, then delete the directory.
/// Used when the worktree goes away. A missing directory is fine.
pub fn discard(dir: &Path) -> Result<()> {
    // Best effort: the directory goes either way.
    let _ = stop(dir);
    remove_dir(dir)
}

/// Discard the runs of linked worktrees not in `live`; returns how many.
pub fn retain_live(common_dir: &Path, live: &[WorktreeKey]) -> Result<usize> {
    let linked = runs_dir(common_dir).join("linked");
    let entries = match fs::read_dir(&linked) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(Error::io(linked, e)),
    };
    let mut dropped = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !live.contains(&WorktreeKey::Linked(name)) {
            discard(&entry.path())?;
            dropped += 1;
        }
    }
    Ok(dropped)
}

fn remove_dir(dir: &Path) -> Result<()> {
    match fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io(dir, e)),
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    /// A pid no process can have (above every OS's pid limit).
    const DEAD_PID: u32 = 999_999_999;

    fn record(dir: &Path, pid: Option<u32>) {
        fs::create_dir_all(dir).unwrap();
        write_record(
            dir,
            &RunRecord {
                prompt: "fix it".into(),
                started_at: 100,
                pid,
                cwd: Some(PathBuf::from("/w")),
                resumed: None,
            },
        )
        .unwrap();
    }

    fn stream(dir: &Path, lines: &[&str]) {
        fs::write(dir.join(STREAM_FILE), lines.join("\n") + "\n").unwrap();
    }

    const INIT: &str = r#"{"type":"system","subtype":"init","session_id":"s-1","cwd":"/w"}"#;
    const TOOL: &str = r#"{"type":"assistant","session_id":"s-1","message":{"content":[{"type":"thinking","thinking":""},{"type":"tool_use","name":"Edit","input":{"file_path":"/w/src/a.rs","old_string":"x"}}]}}"#;
    const TEXT: &str = r#"{"type":"assistant","session_id":"s-1","message":{"content":[{"type":"text","text":"\n  All tests pass now.\nMore."}]}}"#;
    const OK: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"Fixed the bug.","num_turns":7,"total_cost_usd":0.4321,"duration_ms":61000,"permission_denials":[{"tool_name":"Bash"}],"session_id":"s-1"}"#;

    #[test]
    fn missing_run_is_none() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(read(&tmp.path().join("nope")).unwrap(), None);
    }

    #[test]
    fn running_run_tracks_latest_activity() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        record(dir, Some(42));
        stream(dir, &[INIT, TOOL]);
        let run = read_with(dir, |pid| pid == 42).unwrap().unwrap();
        assert_eq!(run.state, RunState::Running);
        assert_eq!(run.prompt, "fix it");
        assert_eq!(run.session_id.as_deref(), Some("s-1"));
        assert_eq!(run.activity.as_deref(), Some("Edit src/a.rs"));
        assert_eq!(run.result, None);

        stream(dir, &[INIT, TOOL, TEXT, "{\"type\":\"assist"]);
        let run = read_with(dir, |_| true).unwrap().unwrap();
        assert_eq!(run.activity.as_deref(), Some("All tests pass now."));
    }

    #[test]
    fn starting_run_without_pid_counts_as_running() {
        let tmp = tempfile::tempdir().unwrap();
        record(tmp.path(), None);
        let run = read_with(tmp.path(), |_| false).unwrap().unwrap();
        assert_eq!(run.state, RunState::Running);
    }

    #[test]
    fn dead_process_without_exit_is_interrupted() {
        let tmp = tempfile::tempdir().unwrap();
        record(tmp.path(), Some(42));
        let run = read_with(tmp.path(), |_| false).unwrap().unwrap();
        assert_eq!(run.state, RunState::Interrupted);
        assert_eq!(run.finished_at, None);
    }

    #[test]
    fn success_reports_result_and_usage() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        record(dir, Some(42));
        stream(dir, &[INIT, TOOL, TEXT, OK]);
        fs::write(dir.join(EXIT_FILE), "0\n").unwrap();
        let run = read_with(dir, |_| true).unwrap().unwrap();
        assert_eq!(run.state, RunState::Succeeded);
        assert_eq!(run.exit_code, Some(0));
        assert!(run.finished_at.is_some());
        assert_eq!(run.result.as_deref(), Some("Fixed the bug."));
        assert_eq!(run.turns, Some(7));
        assert_eq!(run.cost_micros, Some(432_100));
        assert_eq!(run.cost_display().as_deref(), Some("$0.43"));
        assert_eq!(run.duration_ms, Some(61_000));
        assert_eq!(run.permission_denials, 1);
    }

    #[test]
    fn error_result_or_nonzero_exit_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        record(dir, Some(42));
        stream(
            dir,
            &[
                INIT,
                r#"{"type":"result","subtype":"error_max_turns","is_error":true,"num_turns":30}"#,
            ],
        );
        fs::write(dir.join(EXIT_FILE), "0").unwrap();
        let run = read_with(dir, |_| true).unwrap().unwrap();
        assert_eq!(run.state, RunState::Failed);
        assert_eq!(run.result.as_deref(), Some("error max turns"));

        stream(dir, &[INIT]);
        fs::write(dir.join(EXIT_FILE), "1").unwrap();
        fs::write(
            dir.join(STDERR_FILE),
            "noise\n\nError: Invalid API key\n   \n",
        )
        .unwrap();
        let run = read_with(dir, |_| true).unwrap().unwrap();
        assert_eq!(run.state, RunState::Failed);
        assert_eq!(run.exit_code, Some(1));
        assert_eq!(run.result.as_deref(), Some("noise\nError: Invalid API key"));

        fs::remove_file(dir.join(STDERR_FILE)).unwrap();
        let run = read_with(dir, |_| true).unwrap().unwrap();
        assert_eq!(run.result.as_deref(), Some("claude exited with status 1"));
    }

    #[test]
    fn stopped_marker_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        record(dir, Some(42));
        fs::write(dir.join(STOPPED_FILE), "").unwrap();
        let run = read_with(dir, |_| true).unwrap().unwrap();
        assert_eq!(run.state, RunState::Stopped);
        assert!(run.finished_at.is_some());
    }

    #[test]
    fn corrupt_record_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join(RECORD_FILE), "{").unwrap();
        assert!(read(tmp.path()).is_err());
    }

    #[test]
    fn huge_last_event_grows_the_window() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        record(dir, Some(1));
        let big = format!(
            r#"{{"type":"user","session_id":"s-big","message":{{"content":[{{"type":"tool_result","content":"{}"}}]}}}}"#,
            "x".repeat(usize::try_from(TAIL_START).unwrap() * 2)
        );
        stream(dir, &[INIT, TOOL, &big]);
        let run = read_with(dir, |_| true).unwrap().unwrap();
        assert_eq!(run.session_id.as_deref(), Some("s-big"));
    }

    #[test]
    fn tail_drops_partial_first_line() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("f");
        fs::write(&path, "first line\nsecond\nthird\n").unwrap();
        assert_eq!(
            read_tail(&path, 1000).unwrap(),
            "first line\nsecond\nthird\n"
        );
        assert_eq!(read_tail(&path, 10).unwrap(), "third\n");
        assert_eq!(read_tail(&tmp.path().join("missing"), 10).unwrap(), "");
    }

    #[test]
    fn tool_descriptions() {
        let cwd = Path::new("/w");
        let d = |name: &str, input: &str| {
            describe_tool(name, serde_json::from_str(input).ok().as_ref(), Some(cwd))
        };
        assert_eq!(d("Read", r#"{"file_path":"/w/a/b.rs"}"#), "Read a/b.rs");
        assert_eq!(
            d("Read", r#"{"file_path":"/elsewhere/x"}"#),
            "Read /elsewhere/x"
        );
        assert_eq!(
            d(
                "Bash",
                r#"{"command":"cargo test\n--all","description":"Run tests"}"#
            ),
            "Bash cargo test"
        );
        assert_eq!(d("Grep", r#"{"pattern":"fn main"}"#), "Grep fn main");
        assert_eq!(d("TodoWrite", r#"{"todos":[]}"#), "TodoWrite");
        assert_eq!(d("X", "null"), "X");
        assert_eq!(first_line(&"y".repeat(500)).len(), ACTIVITY_MAX_CHARS);
    }

    #[test]
    fn argv_building() {
        let cmd = vec![
            "claude".to_owned(),
            "--model".to_owned(),
            "sonnet".to_owned(),
        ];
        assert_eq!(
            run_argv(&cmd, Some(&Resume::Id("abc".into()))),
            [
                "claude",
                "--model",
                "sonnet",
                "--resume",
                "abc",
                "-p",
                "--output-format",
                "stream-json",
                "--verbose"
            ]
        );
        assert_eq!(interactive_argv(&cmd[..1], None), ["claude"]);
        assert_eq!(
            interactive_argv(&cmd[..1], Some(&Resume::Latest)),
            ["claude", "--continue"]
        );
    }

    #[test]
    fn has_session_looks_in_the_folder_claude_names_after_the_path() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let config = root.join("claude");
        let worktree = root.join("repo.worktrees").join("feat_x");
        fs::create_dir_all(&worktree).unwrap();
        assert!(!has_session_in(&config, &worktree), "no projects dir");

        let folder: String = worktree.to_string_lossy().replace(['/', '.', '_'], "-");
        let project = config.join("projects").join(folder);
        fs::create_dir_all(project.join("s-1").join("subagents")).unwrap();
        fs::write(project.join("notes.txt"), "").unwrap();
        assert!(!has_session_in(&config, &worktree), "no session file");

        fs::write(project.join("s-1.jsonl"), "{}\n").unwrap();
        assert!(has_session_in(&config, &worktree));
        assert!(
            !has_session_in(&config, &root.join("repo")),
            "other directories have their own folder"
        );
    }

    #[test]
    fn run_dirs_keep_main_apart() {
        let common = Path::new("/r/.git");
        assert_eq!(
            run_dir(common, &WorktreeKey::Main),
            Path::new("/r/.git/wt/runs/main")
        );
        assert_eq!(
            run_dir(common, &WorktreeKey::Linked("main".into())),
            Path::new("/r/.git/wt/runs/linked/main")
        );
    }

    #[test]
    fn cost_rounding() {
        let mut run = ClaudeRun {
            prompt: String::new(),
            started_at: 10,
            pid: None,
            resumed: None,
            state: RunState::Succeeded,
            exit_code: Some(0),
            finished_at: Some(70),
            session_id: None,
            activity: None,
            result: None,
            turns: None,
            cost_micros: Some(1_995_000),
            duration_ms: None,
            permission_denials: 0,
        };
        assert_eq!(run.cost_display().as_deref(), Some("$2.00"));
        run.cost_micros = Some(4_999);
        assert_eq!(run.cost_display().as_deref(), Some("$0.00"));
        assert_eq!(run.elapsed_secs(1_000), 60);
        run.finished_at = None;
        assert_eq!(run.elapsed_secs(1_000), 990);
        assert_eq!(usd_to_micros(-1.0), None);
        assert_eq!(usd_to_micros(f64::NAN), None);
    }

    /// Install an executable `sh` script.
    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn wait_finished(dir: &Path) -> ClaudeRun {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let run = read(dir).unwrap().unwrap();
            if run.state.is_finished() || Instant::now() > deadline {
                return run;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn start_runs_command_in_worktree_with_prompt_on_stdin() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let worktree = root.join("wt");
        fs::create_dir(&worktree).unwrap();
        // A fake claude: echoes its argv, cwd and stdin as stream-json.
        let fake = script(
            &root,
            "fake-claude",
            r#"prompt=$(cat)
printf '{"type":"system","subtype":"init","session_id":"sess"}\n'
printf '{"type":"result","subtype":"success","is_error":false,"result":"%s|%s|%s","session_id":"sess"}\n' "$prompt" "$(pwd)" "$*"
"#,
        );
        let dir = root.join("run");
        let command = vec![
            fake.display().to_string(),
            "--model".to_owned(),
            "x".to_owned(),
        ];
        let (run, mut child) = start(
            &dir,
            &StartRequest {
                worktree: &worktree,
                prompt: "do it",
                resume: Some(&Resume::Id("old".into())),
                command: &command,
                notify: None,
                now: 5,
            },
        )
        .unwrap();
        assert_eq!(run.started_at, 5);
        assert_eq!(run.resumed.as_deref(), Some("old"));
        assert!(run.pid.is_some());
        child.wait().unwrap();
        let run = wait_finished(&dir);
        assert_eq!(run.state, RunState::Succeeded, "{run:?}");
        assert_eq!(
            run.result.as_deref(),
            Some(
                format!(
                    "do it|{}|--model x --resume old -p --output-format stream-json --verbose",
                    worktree.display()
                )
                .as_str()
            )
        );
        assert_eq!(run.session_id.as_deref(), Some("sess"));

        // A finished run is replaced by the next one.
        let (_, mut child) = start(
            &dir,
            &StartRequest {
                worktree: &worktree,
                prompt: "again",
                resume: None,
                command: &command,
                notify: None,
                now: 6,
            },
        )
        .unwrap();
        child.wait().unwrap();
        let run = wait_finished(&dir);
        assert!(run.result.unwrap().starts_with("again|"));
    }

    #[test]
    fn notify_command_runs_after_the_exit_is_recorded() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let fake = script(&root, "fake-claude", "cat >/dev/null\nexit 3\n");
        let dir = root.join("run");
        let out = root.join("notified");
        let notify = format!(
            "test -f \"{}/exit\" && printf '%s %s' \"$WT_EXIT_CODE\" \"$WT_WORKTREE\" > \"{}\"",
            dir.display(),
            out.display()
        );
        let command = vec![fake.display().to_string()];
        let (_, mut child) = start(
            &dir,
            &StartRequest {
                worktree: &root,
                prompt: "p",
                resume: None,
                command: &command,
                notify: Some(&notify),
                now: 0,
            },
        )
        .unwrap();
        child.wait().unwrap();
        assert_eq!(wait_finished(&dir).exit_code, Some(3));
        assert_eq!(
            fs::read_to_string(&out).unwrap(),
            format!("3 {}", root.display())
        );
    }

    #[test]
    fn start_reports_missing_program_as_failed_run() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("run");
        let command = vec!["/nonexistent/claude-wt-test".to_owned()];
        let (_, mut child) = start(
            &dir,
            &StartRequest {
                worktree: tmp.path(),
                prompt: "p",
                resume: None,
                command: &command,
                notify: None,
                now: 0,
            },
        )
        .unwrap();
        child.wait().unwrap();
        let run = wait_finished(&dir);
        assert_eq!(run.state, RunState::Failed);
        assert_eq!(run.exit_code, Some(127));
        assert!(
            run.result
                .as_deref()
                .unwrap_or_default()
                .contains("claude-wt-test"),
            "{run:?}"
        );
    }

    #[test]
    fn start_refuses_empty_prompt_and_concurrent_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let slow = script(&root, "slow", "sleep 30\n");
        let dir = root.join("run");
        let command = vec![slow.display().to_string()];
        let req = StartRequest {
            worktree: &root,
            prompt: "p",
            resume: None,
            command: &command,
            notify: None,
            now: 0,
        };
        assert!(
            start(
                &dir,
                &StartRequest {
                    prompt: "  ",
                    ..req
                }
            )
            .is_err()
        );
        let (run, mut child) = start(&dir, &req).unwrap();
        assert!(run.is_running());
        let err = start(&dir, &req).unwrap_err().to_string();
        assert!(err.contains("already in progress"), "{err}");

        stop(&dir).unwrap();
        child.wait().unwrap();
        let run = read(&dir).unwrap().unwrap();
        assert_eq!(run.state, RunState::Stopped);
        let pid = run.pid.unwrap();
        // The whole group is gone (the `sleep` child too).
        let group_alive = || {
            Command::new("pgrep")
                .args(["-g", &pid.to_string()])
                .output()
                .is_ok_and(|o| o.status.success())
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while group_alive() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!group_alive(), "process group {pid} survived stop");
        assert!(!wrapper_alive(pid, &dir));
        // Stopping a finished run is a no-op.
        stop(&dir).unwrap();
    }

    #[test]
    fn liveness_requires_matching_wrapper() {
        let tmp = tempfile::tempdir().unwrap();
        // Our own pid is alive but is not a wrapper of this run directory.
        assert!(!wrapper_alive(std::process::id(), tmp.path()));
        assert!(!wrapper_alive(0, tmp.path()));
        assert!(!wrapper_alive(1, tmp.path()));
        assert!(!wrapper_alive(DEAD_PID, tmp.path()));
        // A stale record pointing at an unrelated live pid is interrupted,
        // and stopping it signals nothing.
        record(tmp.path(), Some(std::process::id()));
        let run = read(tmp.path()).unwrap().unwrap();
        assert_eq!(run.state, RunState::Interrupted);
        stop(tmp.path()).unwrap();
    }

    #[test]
    fn discard_and_retain_live() {
        let tmp = tempfile::tempdir().unwrap();
        let common = tmp.path();
        for key in [
            WorktreeKey::Main,
            WorktreeKey::Linked("a".into()),
            WorktreeKey::Linked("b".into()),
        ] {
            record(&run_dir(common, &key), Some(DEAD_PID));
        }
        assert_eq!(
            retain_live(common, &[WorktreeKey::Linked("a".into())]).unwrap(),
            1
        );
        assert!(run_dir(common, &WorktreeKey::Main).exists());
        assert!(run_dir(common, &WorktreeKey::Linked("a".into())).exists());
        assert!(!run_dir(common, &WorktreeKey::Linked("b".into())).exists());
        discard(&run_dir(common, &WorktreeKey::Main)).unwrap();
        discard(&run_dir(common, &WorktreeKey::Main)).unwrap();
        assert!(!run_dir(common, &WorktreeKey::Main).exists());
        assert_eq!(retain_live(&common.join("none"), &[]).unwrap(), 0);
    }
}

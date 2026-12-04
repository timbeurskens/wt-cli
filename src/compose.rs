//! Commit messages and pull requests written by Claude Code in the user's
//! style.
//!
//! When `commit_instructions` / `pr_instructions` are configured, the text
//! `wt` would otherwise use (the worktree's purpose, Claude's summary) is
//! handed to `claude -p` together with the diff, and the instructions go
//! into its system prompt. Claude only writes text here: it runs without
//! tools or MCP servers, and is stopped after [`TIMEOUT`]. If it cannot
//! answer, `wt` falls back to its own text and says so in a note, so
//! publishing never fails over a message.

use std::io::{Read, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use wait_timeout::ChildExt as _;

use crate::config::Config;
use crate::git::Git;

/// Longest diff passed to Claude, in characters.
const MAX_DIFF_CHARS: usize = 60_000;

/// How long Claude may take to write one message.
pub const TIMEOUT: Duration = Duration::from_secs(120);

/// Arguments appended to the Claude command, followed by the system prompt:
/// print mode, no built-in tools (`--tools ""`), no MCP servers and no
/// saved session — writing a message must not touch the worktree.
const ARGS: [&str; 8] = [
    "-p",
    "--output-format",
    "text",
    "--tools",
    "",
    "--strict-mcp-config",
    "--no-session-persistence",
    "--system-prompt",
];

const COMMIT_SYSTEM: &str = "You write git commit messages. Reply with the commit message \
     only: no preamble, no explanation, no code fences. Follow these style instructions:";

const PR_SYSTEM: &str = "You write GitHub pull requests. Reply with the title on the first \
     line, then an empty line, then the description in Markdown: no preamble, no code fences \
     around the whole reply. Follow these style instructions:";

/// Writes commit messages and PRs with Claude, see the module docs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Writer {
    /// Claude command (program + arguments), see [`Config::claude_argv`].
    pub command: Vec<String>,
    /// Style instructions for commit messages; blank: `wt`'s own message.
    pub commit: String,
    /// Style instructions for pull requests; blank: `wt`'s own title/body.
    pub pr: String,
    /// Claude is stopped after this long (default [`TIMEOUT`]).
    pub timeout: Duration,
}

/// No instructions: `wt` writes everything itself.
impl Default for Writer {
    fn default() -> Self {
        Self {
            command: Vec::new(),
            commit: String::new(),
            pr: String::new(),
            timeout: TIMEOUT,
        }
    }
}

impl Writer {
    /// The writer `config` describes.
    pub fn new(config: &Config) -> Self {
        Self {
            command: config.claude_argv(),
            commit: config.commit_instructions.trim().to_owned(),
            pr: config.pr_instructions.trim().to_owned(),
            timeout: TIMEOUT,
        }
    }

    /// Message for the changes staged in the worktree of `git`, described
    /// by `fallback` (used as is without commit instructions, or if Claude
    /// fails, in which case a note is pushed onto `notes`).
    pub fn commit_message(&self, git: &Git, fallback: &str, notes: &mut Vec<String>) -> String {
        if self.commit.is_empty() {
            return fallback.to_owned();
        }
        let result = staged_diff(git).and_then(|diff| {
            let prompt = format!(
                "Write the commit message for the staged changes below.\n\n\
                 The author describes the work as: {fallback}\n\n{diff}"
            );
            self.ask(git.dir(), COMMIT_SYSTEM, &self.commit, &prompt)
        });
        result.unwrap_or_else(|e| {
            notes.push(format!("Claude could not write the commit message ({e})"));
            fallback.to_owned()
        })
    }

    /// Title and body of a PR for the commits of the worktree of `git`
    /// since `base`; `title` / `body` are `wt`'s own (see
    /// [`Writer::commit_message`] for the fallback).
    pub fn pull_request(
        &self,
        git: &Git,
        base: Option<&str>,
        title: &str,
        body: &str,
        notes: &mut Vec<String>,
    ) -> (String, String) {
        if self.pr.is_empty() {
            return (title.to_owned(), body.to_owned());
        }
        let result = branch_changes(git, base).and_then(|changes| {
            let prompt = format!(
                "Write the pull request for the changes below.\n\n\
                 Working title: {title}\n\nNotes from the author:\n{body}\n\n{changes}"
            );
            let reply = self.ask(git.dir(), PR_SYSTEM, &self.pr, &prompt)?;
            split_pull_request(&reply).ok_or_else(|| "it replied without a title".to_owned())
        });
        result.unwrap_or_else(|e| {
            notes.push(format!("Claude could not write the pull request ({e})"));
            (title.to_owned(), body.to_owned())
        })
    }

    /// Run Claude in `dir` with `system` + `instructions` as its system
    /// prompt and `prompt` on stdin; its reply, without code fences.
    fn ask(
        &self,
        dir: &Path,
        system: &str,
        instructions: &str,
        prompt: &str,
    ) -> Result<String, String> {
        let (program, args) = self
            .command
            .split_first()
            .ok_or("no Claude command configured")?;
        let mut child = Command::new(program)
            .args(args)
            .args(ARGS)
            .arg(format!("{system}\n\n{instructions}"))
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot run {program}: {e}"))?;
        // Pipes are written and drained on their own threads so a large
        // prompt or reply cannot deadlock while we wait with a timeout.
        if let Some(mut stdin) = child.stdin.take() {
            let prompt = prompt.to_owned();
            thread::spawn(move || stdin.write_all(prompt.as_bytes()));
        }
        let stdout = child.stdout.take().map(drain);
        let stderr = child.stderr.take().map(drain);
        let status = match child.wait_timeout(self.timeout) {
            Ok(Some(status)) => status,
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{program} did not answer within {} s",
                    self.timeout.as_secs()
                ));
            }
            Err(e) => return Err(format!("{program} failed: {e}")),
        };
        let collect = |h: Option<JoinHandle<Vec<u8>>>| {
            let bytes = h.and_then(|h| h.join().ok()).unwrap_or_default();
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let (stdout, stderr) = (collect(stdout), collect(stderr));
        if !status.success() {
            let why = stderr.lines().map(str::trim).find(|l| !l.is_empty());
            return Err(why.map_or_else(|| format!("{program} {status}"), str::to_owned));
        }
        let reply = strip_fences(stdout.trim()).to_owned();
        if reply.is_empty() {
            return Err("it replied with nothing".to_owned());
        }
        Ok(reply)
    }
}

/// Read `pipe` to the end on another thread.
fn drain(mut pipe: impl Read + Send + 'static) -> JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        buf
    })
}

/// Stat and patch of the staged changes.
fn staged_diff(git: &Git) -> Result<String, String> {
    let stat = run(git, &["diff", "--cached", "--stat"])?;
    let patch = run(git, &["diff", "--cached", "--no-color", "--no-ext-diff"])?;
    Ok(format!("Diff:\n{stat}\n{}", truncate(&patch)))
}

/// Commit log and diff of HEAD since its merge base with `base` (HEAD's
/// last commit without a usable base).
fn branch_changes(git: &Git, base: Option<&str>) -> Result<String, String> {
    let range = match base {
        Some(b) => {
            let merge_base = git
                .run(["merge-base", b, "HEAD"])
                .map_err(|_| format!("the branch shares no history with {b}"))?;
            format!("{}..HEAD", merge_base.trim())
        }
        None => "HEAD~1..HEAD".to_owned(),
    };
    let log = run(
        git,
        &["log", "--no-show-signature", "--format=- %s%n%b", &range],
    )?;
    let stat = run(git, &["diff", "--stat", &range])?;
    let patch = run(git, &["diff", "--no-color", "--no-ext-diff", &range])?;
    Ok(format!(
        "Commits:\n{log}\nDiff:\n{stat}\n{}",
        truncate(&patch)
    ))
}

fn run(git: &Git, args: &[&str]) -> Result<String, String> {
    git.run(args).map_err(|e| e.to_string())
}

/// `patch` cut at [`MAX_DIFF_CHARS`], with a marker when cut.
fn truncate(patch: &str) -> String {
    match patch.char_indices().nth(MAX_DIFF_CHARS) {
        Some((cut, _)) => format!("{}\n[diff truncated]", &patch[..cut]),
        None => patch.to_owned(),
    }
}

/// `reply` without a code fence wrapped around all of it.
fn strip_fences(reply: &str) -> &str {
    let Some(inner) = reply.strip_prefix("```") else {
        return reply;
    };
    let Some(inner) = inner.strip_suffix("```") else {
        return reply;
    };
    // Drop the info string (```markdown) on the opening line.
    inner
        .split_once('\n')
        .map_or(inner, |(_, rest)| rest)
        .trim()
}

/// Title (first non-empty line, without a Markdown heading marker) and
/// body (the rest) of a PR reply.
fn split_pull_request(reply: &str) -> Option<(String, String)> {
    let reply = reply.trim_start();
    let (title, body) = reply.split_once('\n').unwrap_or((reply, ""));
    let title = title.trim().trim_start_matches('#').trim();
    (!title.is_empty()).then(|| (title.to_owned(), body.trim().to_owned()))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::testutil::git;

    /// Fake `claude` that records its arguments and stdin in `dir` and
    /// replies with `reply`.
    fn fake_claude(dir: &Path, reply: &str) -> Vec<String> {
        let script = dir.join("claude");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{d}/args'\ncat > '{d}/stdin'\nprintf '%s' '{reply}'\n",
                d = dir.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        vec![
            script.display().to_string(),
            "--model".into(),
            "haiku".into(),
        ]
    }

    fn repo() -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap().join("repo");
        std::fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q"]);
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "init"]);
        git(&root, &["checkout", "-q", "-b", "feat"]);
        std::fs::write(root.join("b.txt"), "hello b\n").unwrap();
        git(&root, &["add", "."]);
        (tmp, root)
    }

    #[test]
    fn without_instructions_wt_text_is_used() {
        let (_tmp, root) = repo();
        let writer = Writer {
            command: vec!["/nonexistent/claude".into()],
            ..Writer::default()
        };
        let mut notes = Vec::new();
        let git = Git::new(&root);
        assert_eq!(writer.commit_message(&git, "Add b", &mut notes), "Add b");
        assert_eq!(
            writer.pull_request(&git, Some("main"), "T", "B", &mut notes),
            ("T".to_owned(), "B".to_owned())
        );
        assert_eq!(notes, Vec::<String>::new());
    }

    #[test]
    fn commit_message_follows_the_instructions() {
        let (tmp, root) = repo();
        let writer = Writer {
            command: fake_claude(tmp.path(), "feat: add b\n\nSays hello."),
            commit: "Use conventional commits.".into(),
            ..Writer::default()
        };
        let mut notes = Vec::new();
        let message = writer.commit_message(&Git::new(&root), "Add b", &mut notes);
        assert_eq!(message, "feat: add b\n\nSays hello.");
        assert_eq!(notes, Vec::<String>::new());

        let args = std::fs::read_to_string(tmp.path().join("args")).unwrap();
        let args: Vec<&str> = args.lines().collect();
        assert_eq!(
            &args[..10],
            [
                "--model",
                "haiku",
                "-p",
                "--output-format",
                "text",
                "--tools",
                "",
                "--strict-mcp-config",
                "--no-session-persistence",
                "--system-prompt"
            ],
            "no tools, no MCP servers, no saved session"
        );
        assert!(args.contains(&"Use conventional commits."), "{args:?}");
        let stdin = std::fs::read_to_string(tmp.path().join("stdin")).unwrap();
        assert!(
            stdin.contains("Add b") && stdin.contains("+hello b"),
            "{stdin}"
        );
    }

    #[test]
    fn pull_request_is_split_into_title_and_body() {
        let (tmp, root) = repo();
        git(&root, &["commit", "-q", "-m", "add b"]);
        let writer = Writer {
            command: fake_claude(tmp.path(), "# Add b\n\n## Why\nGreeting."),
            pr: "Use a Why section.".into(),
            ..Writer::default()
        };
        let mut notes = Vec::new();
        let pr = writer.pull_request(&Git::new(&root), Some("main"), "T", "B", &mut notes);
        assert_eq!(pr, ("Add b".to_owned(), "## Why\nGreeting.".to_owned()));
        let stdin = std::fs::read_to_string(tmp.path().join("stdin")).unwrap();
        assert!(
            stdin.contains("- add b") && stdin.contains("+hello b"),
            "{stdin}"
        );

        // Without history shared with the base there is nothing to describe.
        let pr = writer.pull_request(&Git::new(&root), Some("nope"), "T", "B", &mut notes);
        assert_eq!(pr, ("T".to_owned(), "B".to_owned()));
        assert!(
            notes[0].contains("shares no history with nope"),
            "{notes:?}"
        );
    }

    #[test]
    fn a_claude_that_does_not_answer_is_stopped() {
        let (tmp, root) = repo();
        let script = tmp.path().join("claude");
        std::fs::write(&script, "#!/bin/sh\ncat > /dev/null\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let writer = Writer {
            command: vec![script.display().to_string()],
            commit: "x".into(),
            timeout: Duration::from_millis(300),
            ..Writer::default()
        };
        let mut notes = Vec::new();
        let started = std::time::Instant::now();
        assert_eq!(
            writer.commit_message(&Git::new(&root), "Add b", &mut notes),
            "Add b"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(notes[0].contains("did not answer within"), "{notes:?}");
    }

    #[test]
    fn failures_fall_back_with_a_note() {
        let (_tmp, root) = repo();
        let writer = Writer {
            command: vec!["/nonexistent/claude".into()],
            commit: "x".into(),
            pr: "y".into(),
            ..Writer::default()
        };
        let mut notes = Vec::new();
        let git = Git::new(&root);
        assert_eq!(writer.commit_message(&git, "Add b", &mut notes), "Add b");
        assert_eq!(writer.pull_request(&git, None, "T", "B", &mut notes).0, "T");
        assert_eq!(notes.len(), 2);
        assert!(
            notes[0].contains("cannot run /nonexistent/claude"),
            "{notes:?}"
        );
    }

    #[test]
    fn reply_cleanup() {
        assert_eq!(strip_fences("```\nfix: x\n```"), "fix: x");
        assert_eq!(
            strip_fences("```text\nfix: x\n\nbody\n```"),
            "fix: x\n\nbody"
        );
        assert_eq!(strip_fences("fix: `x`"), "fix: `x`");
        assert_eq!(
            split_pull_request("\n\nTitle\nbody"),
            Some(("Title".into(), "body".into()))
        );
        assert_eq!(
            split_pull_request("Only a title"),
            Some(("Only a title".into(), String::new()))
        );
        assert_eq!(split_pull_request("#\nbody"), None);
        let long = "x".repeat(MAX_DIFF_CHARS + 10);
        assert!(truncate(&long).ends_with("[diff truncated]"));
        assert_eq!(truncate("short"), "short");
    }
}

//! Pull requests and CI checks from GitHub, through the `gh` CLI.
//!
//! One `gh pr list` call per refresh fetches the most recent pull requests
//! of the repository; each worktree is matched to the PR whose head is its
//! branch. `gh` handles authentication and GitHub Enterprise hosts, so `wt`
//! never sees a token. Without `gh`, without a GitHub remote or without a
//! login the feature switches itself off ([`PrError::permanent`]).
//!
//! Parsing and every decision made from a PR (overall check status, the
//! suggested workflow state, whether a merged worktree may be cleaned up)
//! are pure functions, tested against literal `gh` output.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::Path;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::meta::WorkState;

/// The `gh` program.
pub const GH: &str = "gh";

/// How many of the most recent PRs `gh pr list` fetches.
pub const PR_LIMIT: u32 = 100;

/// Fields requested from `gh pr list --json`.
const PR_FIELDS: &str = "number,title,url,state,isDraft,reviewDecision,headRefName,\
                         headRefOid,isCrossRepository,statusCheckRollup";

/// Lifecycle of a pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PrState {
    Open,
    Draft,
    Merged,
    Closed,
}

impl PrState {
    /// Still open (draft or ready for review).
    pub fn is_open(self) -> bool {
        matches!(self, Self::Open | Self::Draft)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Draft => "draft",
            Self::Merged => "merged",
            Self::Closed => "closed",
        }
    }

    /// Preference when several PRs share a head branch: an open PR is the
    /// current one, a merged one beats one closed without merging.
    fn rank(self) -> u8 {
        match self {
            Self::Open | Self::Draft => 2,
            Self::Merged => 1,
            Self::Closed => 0,
        }
    }
}

/// Review decision of an open PR (absent when the repository requires none).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Review {
    Approved,
    ChangesRequested,
    ReviewRequired,
}

impl Review {
    pub fn label(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::ChangesRequested => "changes requested",
            Self::ReviewRequired => "review required",
        }
    }
}

/// Combined state of all CI checks and commit statuses of a PR.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Checks {
    /// No checks reported.
    #[default]
    None,
    /// At least one check is still running (and none failed).
    Pending,
    /// Every check passed (or was skipped / neutral).
    Passing,
    /// At least one check failed.
    Failing,
}

impl Checks {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "no checks",
            Self::Pending => "checks running",
            Self::Passing => "checks passed",
            Self::Failing => "checks failed",
        }
    }
}

/// A pull request as `wt` uses it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PullRequest {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub state: PrState,
    pub review: Option<Review>,
    pub checks: Checks,
    /// Head branch name (in this repository).
    #[serde(skip)]
    pub branch: String,
    /// Commit the PR head pointed to when it was fetched.
    #[serde(skip)]
    pub head_oid: String,
}

/// Why PRs could not be loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrError {
    pub message: String,
    /// The repository cannot have PRs here (no `gh`, no GitHub remote, not
    /// logged in): stop asking until the user refreshes by hand.
    pub permanent: bool,
}

impl std::fmt::Display for PrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

// ------------------------------------------------------------- loading

/// Fetch the most recent PRs of the repository at `root` with `gh`.
pub fn load(root: &Path) -> Result<Vec<PullRequest>, PrError> {
    load_with(GH, root)
}

/// [`load`] with an explicit `gh` program.
pub fn load_with(program: &str, root: &Path) -> Result<Vec<PullRequest>, PrError> {
    list(program, root, &[])
}

/// `gh pr list` (all states, newest [`PR_LIMIT`]) with `filter` arguments.
fn list(program: &str, root: &Path, filter: &[&str]) -> Result<Vec<PullRequest>, PrError> {
    let limit = PR_LIMIT.to_string();
    let mut args = vec![
        "pr", "list", "--state", "all", "--limit", &limit, "--json", PR_FIELDS,
    ];
    args.extend_from_slice(filter);
    let out = gh(program, root, &args)?;
    parse_pr_list(&out).map_err(|e| PrError {
        message: format!("unexpected output from gh pr list: {e}"),
        permanent: false,
    })
}

/// The PR whose head is `branch`, if any (see [`by_branch`] for the choice).
pub fn for_branch(root: &Path, branch: &str) -> Result<Option<PullRequest>, PrError> {
    for_branch_with(GH, root, branch)
}

/// [`for_branch`] with an explicit `gh` program.
pub fn for_branch_with(
    program: &str,
    root: &Path,
    branch: &str,
) -> Result<Option<PullRequest>, PrError> {
    Ok(by_branch(list(program, root, &["--head", branch])?).remove(branch))
}

/// Open a PR for `branch` against `base` (if given) with the `gh` at
/// `program` and return its URL.
pub fn create_pr(
    program: &str,
    worktree: &Path,
    branch: &str,
    base: Option<&str>,
    title: &str,
    body: &str,
) -> Result<String, PrError> {
    let mut args = vec![
        "pr", "create", "--head", branch, "--title", title, "--body", body,
    ];
    if let Some(base) = base {
        args.extend(["--base", base]);
    }
    let out = gh(program, worktree, &args)?;
    // `gh pr create` prints the URL as its last line.
    out.lines()
        .rev()
        .map(str::trim)
        .find(|l| l.starts_with("http"))
        .map(str::to_owned)
        .ok_or_else(|| PrError {
            message: format!("gh pr create printed no URL: {}", out.trim()),
            permanent: false,
        })
}

/// Run `gh` in `dir` without any chance of prompting; stdout on success.
fn gh(program: &str, dir: &Path, args: &[&str]) -> Result<String, PrError> {
    let output = Command::new(program)
        .args(args)
        .current_dir(dir)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| PrError {
            message: if e.kind() == ErrorKind::NotFound {
                "the GitHub CLI (gh) is not installed".to_owned()
            } else {
                format!("cannot run gh: {e}")
            },
            permanent: e.kind() == ErrorKind::NotFound,
        })?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let message = stderr
        .trim()
        .lines()
        .next()
        .unwrap_or("gh failed")
        .to_owned();
    Err(PrError {
        permanent: is_permanent(&stderr),
        message,
    })
}

/// `gh` errors that will not go away by retrying.
fn is_permanent(stderr: &str) -> bool {
    let s = stderr.to_lowercase();
    [
        "no git remotes",
        "none of the git remotes",
        "not a git repository",
        "gh auth login",
        "could not resolve to a repository",
    ]
    .iter()
    .any(|needle| s.contains(needle))
}

// ------------------------------------------------------------- parsing

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPr {
    number: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    state: String,
    #[serde(default)]
    is_draft: bool,
    #[serde(default)]
    review_decision: Option<String>,
    head_ref_name: String,
    #[serde(default)]
    head_ref_oid: String,
    #[serde(default)]
    is_cross_repository: bool,
    #[serde(default)]
    status_check_rollup: Option<Vec<RawCheck>>,
}

/// A `CheckRun` (status + conclusion) or a `StatusContext` (state).
#[derive(Debug, Deserialize)]
struct RawCheck {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    state: Option<String>,
}

/// Parse `gh pr list --json …` output. PRs from forks are dropped: their
/// head branch names live in another repository and would match local
/// branches of the same name by accident.
pub fn parse_pr_list(json: &str) -> Result<Vec<PullRequest>, serde_json::Error> {
    let raw: Vec<RawPr> = serde_json::from_str(json)?;
    Ok(raw
        .into_iter()
        .filter(|p| !p.is_cross_repository)
        .map(|p| PullRequest {
            number: p.number,
            title: p.title,
            url: p.url,
            state: match p.state.as_str() {
                "MERGED" => PrState::Merged,
                "CLOSED" => PrState::Closed,
                _ if p.is_draft => PrState::Draft,
                _ => PrState::Open,
            },
            review: match p.review_decision.as_deref() {
                Some("APPROVED") => Some(Review::Approved),
                Some("CHANGES_REQUESTED") => Some(Review::ChangesRequested),
                Some("REVIEW_REQUIRED") => Some(Review::ReviewRequired),
                _ => None,
            },
            checks: rollup(p.status_check_rollup.as_deref().unwrap_or_default()),
            branch: p.head_ref_name,
            head_oid: p.head_ref_oid,
        })
        .collect())
}

/// Combine individual checks: any failure fails, else anything unfinished
/// is pending, else passing.
fn rollup(checks: &[RawCheck]) -> Checks {
    if checks.is_empty() {
        return Checks::None;
    }
    let mut pending = false;
    for check in checks {
        let verdict = match (&check.state, &check.status, &check.conclusion) {
            // StatusContext.
            (Some(state), _, _) => match state.as_str() {
                "SUCCESS" => Checks::Passing,
                "PENDING" | "EXPECTED" => Checks::Pending,
                _ => Checks::Failing,
            },
            // CheckRun still queued / in progress.
            (None, Some(status), _) if status != "COMPLETED" => Checks::Pending,
            (None, _, Some(conclusion)) => match conclusion.as_str() {
                "SUCCESS" | "NEUTRAL" | "SKIPPED" | "STALE" | "" => Checks::Passing,
                _ => Checks::Failing,
            },
            (None, _, None) => Checks::Pending,
        };
        match verdict {
            Checks::Failing => return Checks::Failing,
            Checks::Pending => pending = true,
            Checks::None | Checks::Passing => {}
        }
    }
    if pending {
        Checks::Pending
    } else {
        Checks::Passing
    }
}

/// Index PRs by head branch. When several PRs share a branch the open one
/// wins, then a merged one, then the newest (highest number).
pub fn by_branch(prs: Vec<PullRequest>) -> HashMap<String, PullRequest> {
    let mut map: HashMap<String, PullRequest> = HashMap::new();
    for pr in prs {
        let better = map
            .get(&pr.branch)
            .is_none_or(|cur| (pr.state.rank(), pr.number) > (cur.state.rank(), cur.number));
        if better {
            map.insert(pr.branch.clone(), pr);
        }
    }
    map
}

// ----------------------------------------------------------- decisions

/// The workflow state a PR implies, if it differs from `current` and the
/// change is one the user would want. Never overrides a state set on
/// purpose (`blocked`, `planned`, `paused`) for an open PR, and never
/// re-opens a `done` worktree.
pub fn suggested_state(pr: &PullRequest, current: WorkState) -> Option<WorkState> {
    let wanted = match pr.state {
        PrState::Merged => WorkState::Done,
        PrState::Closed => return None,
        PrState::Draft => WorkState::Active,
        PrState::Open => {
            if pr.review == Some(Review::ChangesRequested) || pr.checks == Checks::Failing {
                WorkState::Active
            } else {
                WorkState::Review
            }
        }
    };
    let adjustable = match wanted {
        WorkState::Done => current != WorkState::Done,
        _ => matches!(current, WorkState::Active | WorkState::Review),
    };
    (adjustable && wanted != current).then_some(wanted)
}

/// Short reason for [`suggested_state`], e.g. `"PR #12 merged"`.
pub fn suggestion_reason(pr: &PullRequest) -> String {
    let what = match pr.state {
        PrState::Merged => "merged",
        PrState::Closed => "closed",
        PrState::Draft => "is a draft",
        PrState::Open => match (pr.review, pr.checks) {
            (Some(Review::ChangesRequested), _) => "has changes requested",
            (_, Checks::Failing) => "has failing checks",
            (Some(Review::Approved), _) => "is approved",
            _ => "is open for review",
        },
    };
    format!("PR #{} {what}", pr.number)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = r#"[
      {"number": 12, "title": "Login", "url": "https://github.com/o/r/pull/12",
       "state": "OPEN", "isDraft": false, "reviewDecision": "APPROVED",
       "headRefName": "feat/login", "headRefOid": "aaa", "isCrossRepository": false,
       "statusCheckRollup": [
         {"__typename": "CheckRun", "status": "COMPLETED", "conclusion": "SUCCESS"},
         {"__typename": "StatusContext", "state": "SUCCESS"}
       ]},
      {"number": 7, "title": "Old login", "url": "u7", "state": "CLOSED", "isDraft": false,
       "reviewDecision": "", "headRefName": "feat/login", "headRefOid": "bbb",
       "isCrossRepository": false, "statusCheckRollup": []},
      {"number": 9, "title": "Docs", "url": "u9", "state": "MERGED", "isDraft": false,
       "reviewDecision": null, "headRefName": "docs", "headRefOid": "ccc",
       "isCrossRepository": false, "statusCheckRollup": null},
      {"number": 15, "title": "Fork", "url": "u15", "state": "OPEN", "isDraft": false,
       "headRefName": "main", "headRefOid": "ddd", "isCrossRepository": true},
      {"number": 16, "title": "WIP", "url": "u16", "state": "OPEN", "isDraft": true,
       "reviewDecision": "REVIEW_REQUIRED", "headRefName": "wip", "headRefOid": "eee",
       "isCrossRepository": false,
       "statusCheckRollup": [{"__typename": "CheckRun", "status": "IN_PROGRESS", "conclusion": ""}]}
    ]"#;

    fn pr(state: PrState, review: Option<Review>, checks: Checks) -> PullRequest {
        PullRequest {
            number: 1,
            title: "t".into(),
            url: "u".into(),
            state,
            review,
            checks,
            branch: "b".into(),
            head_oid: "h".into(),
        }
    }

    fn check(status: Option<&str>, conclusion: Option<&str>, state: Option<&str>) -> RawCheck {
        RawCheck {
            status: status.map(str::to_owned),
            conclusion: conclusion.map(str::to_owned),
            state: state.map(str::to_owned),
        }
    }

    #[test]
    fn parses_gh_output_and_drops_forks() {
        let prs = parse_pr_list(LIST).unwrap();
        assert_eq!(prs.len(), 4, "fork PR dropped");
        let login = &prs[0];
        assert_eq!(login.number, 12);
        assert_eq!(login.state, PrState::Open);
        assert_eq!(login.review, Some(Review::Approved));
        assert_eq!(login.checks, Checks::Passing);
        assert_eq!(login.branch, "feat/login");
        assert_eq!(login.head_oid, "aaa");
        assert_eq!(prs[1].review, None, "empty review decision");
        assert_eq!(prs[2].state, PrState::Merged);
        assert_eq!(prs[2].checks, Checks::None, "null rollup");
        assert_eq!(prs[3].state, PrState::Draft);
        assert_eq!(prs[3].checks, Checks::Pending);
        assert_eq!(parse_pr_list("[]").unwrap(), Vec::new());
        assert!(parse_pr_list("not json").is_err());
    }

    #[test]
    fn by_branch_prefers_open_then_merged_then_newest() {
        let map = by_branch(parse_pr_list(LIST).unwrap());
        assert_eq!(map["feat/login"].number, 12, "open beats closed");
        assert_eq!(map["docs"].number, 9);
        assert!(!map.contains_key("main"), "fork PR ignored");

        let mut a = pr(PrState::Closed, None, Checks::None);
        a.number = 3;
        let mut b = pr(PrState::Merged, None, Checks::None);
        b.number = 2;
        let mut c = pr(PrState::Closed, None, Checks::None);
        c.number = 5;
        let map = by_branch(vec![a, b, c.clone()]);
        assert_eq!(map["b"].number, 2, "merged beats newer closed");
        let mut d = c.clone();
        d.number = 4;
        assert_eq!(by_branch(vec![d, c])["b"].number, 5, "newest closed");
    }

    #[test]
    fn rollup_rules() {
        assert_eq!(rollup(&[]), Checks::None);
        let ok = check(Some("COMPLETED"), Some("SUCCESS"), None);
        let skipped = check(Some("COMPLETED"), Some("SKIPPED"), None);
        let running = check(Some("IN_PROGRESS"), None, None);
        let failed = check(Some("COMPLETED"), Some("FAILURE"), None);
        let timed_out = check(Some("COMPLETED"), Some("TIMED_OUT"), None);
        let status_ok = check(None, None, Some("SUCCESS"));
        let status_pending = check(None, None, Some("PENDING"));
        let status_error = check(None, None, Some("ERROR"));
        assert_eq!(rollup(&[ok, skipped]), Checks::Passing);
        assert_eq!(
            rollup(&[check(Some("COMPLETED"), Some("SUCCESS"), None), running]),
            Checks::Pending
        );
        assert_eq!(
            rollup(&[check(Some("QUEUED"), None, None), failed]),
            Checks::Failing,
            "a failure wins over pending"
        );
        assert_eq!(rollup(&[timed_out]), Checks::Failing);
        assert_eq!(rollup(&[status_ok]), Checks::Passing);
        assert_eq!(rollup(&[status_pending]), Checks::Pending);
        assert_eq!(rollup(&[status_error]), Checks::Failing);
    }

    #[test]
    fn suggestions() {
        use WorkState::{Active, Blocked, Done};
        let merged = pr(PrState::Merged, None, Checks::Passing);
        assert_eq!(suggested_state(&merged, WorkState::Review), Some(Done));
        assert_eq!(suggested_state(&merged, Blocked), Some(Done));
        assert_eq!(suggested_state(&merged, Done), None);

        let open = pr(PrState::Open, Some(Review::ReviewRequired), Checks::Passing);
        assert_eq!(suggested_state(&open, Active), Some(WorkState::Review));
        assert_eq!(suggested_state(&open, WorkState::Review), None);
        assert_eq!(
            suggested_state(&open, Blocked),
            None,
            "deliberate state kept"
        );
        assert_eq!(suggested_state(&open, Done), None);

        let changes = pr(
            PrState::Open,
            Some(Review::ChangesRequested),
            Checks::Passing,
        );
        assert_eq!(suggested_state(&changes, WorkState::Review), Some(Active));
        let red = pr(PrState::Open, Some(Review::Approved), Checks::Failing);
        assert_eq!(suggested_state(&red, WorkState::Review), Some(Active));
        let draft = pr(PrState::Draft, None, Checks::None);
        assert_eq!(suggested_state(&draft, WorkState::Review), Some(Active));
        let closed = pr(PrState::Closed, None, Checks::None);
        assert_eq!(suggested_state(&closed, Active), None);
    }

    #[test]
    fn reasons() {
        let mut p = pr(PrState::Merged, None, Checks::None);
        p.number = 12;
        assert_eq!(suggestion_reason(&p), "PR #12 merged");
        p.state = PrState::Open;
        p.checks = Checks::Failing;
        assert_eq!(suggestion_reason(&p), "PR #12 has failing checks");
        p.review = Some(Review::ChangesRequested);
        assert_eq!(suggestion_reason(&p), "PR #12 has changes requested");
    }

    #[test]
    fn permanent_errors() {
        assert!(is_permanent("no git remotes found"));
        assert!(is_permanent(
            "none of the git remotes configured for this repository point to a known GitHub host"
        ));
        assert!(is_permanent(
            "To get started with GitHub CLI, please run:  gh auth login"
        ));
        assert!(!is_permanent("error connecting to api.github.com"));
    }

    #[test]
    fn serializes_for_json_output() {
        let p = pr(
            PrState::Open,
            Some(Review::ChangesRequested),
            Checks::Pending,
        );
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["state"], "open");
        assert_eq!(v["review"], "changes_requested");
        assert_eq!(v["checks"], "pending");
        assert!(v.get("branch").is_none());
    }
}

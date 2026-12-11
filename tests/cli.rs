//! End-to-end tests of the `wt` binary's non-interactive subcommands,
//! run against throwaway repositories.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A temp directory holding `repo/` (one commit on `main`) plus an empty
/// global git config and a nonexistent wt config, so nothing leaks in from
/// the developer's environment.
struct Fixture {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    repo: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tmp.path()).unwrap();
        let repo = base.join("repo");
        fs::create_dir(&repo).unwrap();
        fs::write(base.join("gitconfig"), "").unwrap();
        let fx = Self {
            _tmp: tmp,
            base,
            repo,
        };
        fx.git(&["init", "-q"]);
        fs::write(fx.repo.join("README"), "hello\n").unwrap();
        fx.git(&["add", "."]);
        fx.git(&["commit", "-q", "-m", "initial commit"]);
        fx
    }

    fn env(&self, cmd: &mut Command) {
        cmd.env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.base.join("gitconfig"))
            .env("WT_CONFIG", self.base.join("wt-config.toml"))
            .env("HOME", &self.base)
            .env("GIT_CEILING_DIRECTORIES", &self.base)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE");
    }

    fn git(&self, args: &[&str]) -> String {
        let mut cmd = Command::new("git");
        cmd.args([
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
        .current_dir(&self.repo);
        self.env(&mut cmd);
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn wt_in(&self, dir: &Path, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_wt"));
        cmd.args(args).current_dir(dir);
        self.env(&mut cmd);
        cmd.output().unwrap()
    }

    fn wt(&self, args: &[&str]) -> Output {
        self.wt_in(&self.repo, args)
    }

    /// Run `wt` and expect success; returns stdout.
    fn ok(&self, args: &[&str]) -> String {
        let out = self.wt(args);
        assert!(
            out.status.success(),
            "wt {args:?} failed\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    /// Run `wt` and expect failure; returns stderr.
    fn fails(&self, args: &[&str]) -> String {
        let out = self.wt(args);
        assert!(!out.status.success(), "wt {args:?} unexpectedly succeeded");
        String::from_utf8(out.stderr).unwrap()
    }

    fn meta(&self) -> String {
        fs::read_to_string(self.repo.join(".git/wt/meta.toml")).unwrap_or_default()
    }

    fn worktree_path(&self, dir: &str) -> PathBuf {
        self.base.join("repo.worktrees").join(dir)
    }
}

fn json(out: &str) -> serde_json::Value {
    serde_json::from_str(out).unwrap_or_else(|e| panic!("invalid json ({e}): {out}"))
}

#[test]
fn list_text_and_json() {
    let fx = Fixture::new();
    fs::write(fx.repo.join("untracked.txt"), "x").unwrap();
    let text = fx.ok(&["list"]);
    assert!(text.contains("main"), "{text}");
    assert!(text.contains("active"), "{text}");
    assert!(text.contains("?1"), "{text}");
    // HOME is the fixture base, so the table abbreviates the path.
    assert!(text.trim_end().ends_with("~/repo"), "{text}");

    let v = json(&fx.ok(&["list", "--json"]));
    let items = v.as_array().unwrap();
    assert_eq!(items.len(), 1);
    let main = &items[0];
    assert_eq!(main["name"], "main");
    assert_eq!(main["branch"], "main");
    assert_eq!(main["is_main"], true);
    assert_eq!(main["state"], "active");
    assert_eq!(main["status"]["untracked"], 1);
    assert_eq!(main["status"]["clean"], false);
    assert_eq!(main["path"], fx.repo.display().to_string());
}

#[test]
fn list_filters_by_state() {
    let fx = Fixture::new();
    fx.ok(&["new", "feat/a", "--state", "review"]);
    fx.ok(&["new", "feat/b"]);
    let v = json(&fx.ok(&["list", "--json", "--state", "rev"]));
    let names: Vec<&str> = v
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["feat/a"]);
    assert!(fx.fails(&["list", "--state", "bogus"]).contains("bogus"));
}

#[test]
fn new_creates_worktree_with_metadata() {
    let fx = Fixture::new();
    let cd = fx.base.join("cd");
    let out = fx.ok(&[
        "new",
        "feat/login",
        "--purpose",
        "OAuth login",
        "--state",
        "planned",
        "--tag",
        "auth,ui",
        "--tag",
        "#backend",
        "--link",
        "https://example.com/1",
        "--cd-file",
        cd.to_str().unwrap(),
    ]);
    let path = fx.worktree_path("feat-login");
    assert_eq!(out.trim(), path.display().to_string());
    assert!(path.join("README").exists());
    assert_eq!(fs::read_to_string(&cd).unwrap(), path.display().to_string());

    let v = json(&fx.ok(&["list", "--json"]));
    let item = v
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["branch"] == "feat/login")
        .unwrap()
        .clone();
    assert_eq!(item["purpose"], "OAuth login");
    assert_eq!(item["state"], "planned");
    assert_eq!(item["tags"], serde_json::json!(["auth", "ui", "backend"]));
    assert_eq!(item["link"], "https://example.com/1");
    assert!(item["created_at"].is_i64());
    assert!(fx.meta().contains("OAuth login"), "{}", fx.meta());
}

#[test]
fn new_checks_out_existing_branch() {
    let fx = Fixture::new();
    fx.git(&["branch", "existing"]);
    let out = fx.ok(&["new", "existing", "--path", "../custom-dir"]);
    let path = fx.base.join("custom-dir");
    assert_eq!(out.trim(), path.display().to_string());
    let head = fx.git(&[
        "-C",
        path.to_str().unwrap(),
        "rev-parse",
        "--abbrev-ref",
        "HEAD",
    ]);
    assert_eq!(head.trim(), "existing");
    // Already checked out → refused.
    assert!(
        fx.fails(&["new", "existing"])
            .contains("already checked out")
    );
    // Invalid names are rejected before touching git.
    assert!(
        fx.fails(&["new", "bad..name"])
            .contains("invalid branch name")
    );
}

#[test]
fn set_and_show() {
    let fx = Fixture::new();
    fx.ok(&["new", "feat/x"]);
    fx.ok(&[
        "set",
        "feat/x",
        "--purpose",
        "Try things",
        "--state",
        "blocked",
        "--tag",
        "a",
        "--pin",
    ]);
    fx.ok(&[
        "set",
        "feat/x",
        "--tag",
        "b",
        "--notes",
        "line one\nline two",
    ]);
    let show = fx.ok(&["show", "feat/x"]);
    assert!(show.contains("feat/x"), "{show}");
    assert!(show.contains("blocked"), "{show}");
    assert!(show.contains("Try things"), "{show}");
    assert!(show.contains("#a #b"), "{show}");
    assert!(show.contains("pinned"), "{show}");
    assert!(show.contains("line two"), "{show}");
    assert!(show.contains("initial commit"), "{show}");

    fx.ok(&[
        "set",
        "feat/x",
        "--clear-tags",
        "--unpin",
        "--link",
        "https://x",
    ]);
    let v = json(&fx.ok(&["list", "--json"]));
    let item = v
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["branch"] == "feat/x")
        .unwrap()
        .clone();
    assert_eq!(item["tags"], serde_json::json!([]));
    assert_eq!(item["pinned"], false);
    assert_eq!(item["link"], "https://x");
    fx.ok(&["set", "feat/x", "--clear-link"]);
    assert!(!fx.meta().contains("https://x"));
}

#[test]
fn set_and_show_default_to_current_worktree() {
    let fx = Fixture::new();
    fx.ok(&["new", "feat/cur"]);
    let wt = fx.worktree_path("feat-cur");
    let sub = wt.join("sub");
    fs::create_dir(&sub).unwrap();
    let out = fx.wt_in(&sub, &["set", "--purpose", "from inside"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = fx.wt_in(&sub, &["show"]);
    let show = String::from_utf8(out.stdout).unwrap();
    assert!(
        show.contains("from inside") && show.contains("feat/cur"),
        "{show}"
    );
    // -C works as a global flag after the subcommand.
    let show = fx.ok(&["show", "-C", wt.to_str().unwrap()]);
    assert!(show.contains("feat/cur"), "{show}");
}

#[test]
fn go_and_path() {
    let fx = Fixture::new();
    fx.ok(&["new", "feat/go", "--purpose", "navigation target"]);
    let path = fx.worktree_path("feat-go");
    let cd = fx.base.join("cd");

    let out = fx.ok(&["go", "feat/go", "--cd-file", cd.to_str().unwrap()]);
    assert_eq!(out, "");
    assert_eq!(fs::read_to_string(&cd).unwrap(), path.display().to_string());

    assert_eq!(fx.ok(&["go", "feat-go"]).trim(), path.display().to_string());
    assert_eq!(
        fx.ok(&["path", "navigation"]).trim(),
        path.display().to_string()
    );
    assert_eq!(
        fx.ok(&["path", "main"]).trim(),
        fx.repo.display().to_string()
    );
    assert!(
        fx.fails(&["path", "zzzqqqxxx"])
            .contains("no worktree matches")
    );
}

#[test]
fn rm_with_and_without_branch() {
    let fx = Fixture::new();
    fx.ok(&["new", "feat/keep", "--purpose", "keep branch"]);
    fx.ok(&["new", "feat/drop", "--purpose", "drop branch"]);

    let out = fx.ok(&["rm", "feat/keep"]);
    assert!(out.contains("Removed"), "{out}");
    assert!(!fx.worktree_path("feat-keep").exists());
    assert!(
        fx.git(&["branch", "--list", "feat/keep"])
            .contains("feat/keep")
    );
    assert!(!fx.meta().contains("keep branch"));

    // Dirty worktree needs --force.
    fs::write(fx.worktree_path("feat-drop").join("dirty.txt"), "x").unwrap();
    fx.fails(&["rm", "feat/drop", "--delete-branch"]);
    let out = fx.ok(&["rm", "feat/drop", "--delete-branch", "--force"]);
    assert!(out.contains("Deleted branch feat/drop"), "{out}");
    assert!(
        !fx.git(&["branch", "--list", "feat/drop"])
            .contains("feat/drop")
    );
    assert!(!fx.meta().contains("drop branch"));

    assert!(fx.fails(&["rm", "main"]).contains("main worktree"));
}

#[test]
fn prune_drops_orphaned_metadata() {
    let fx = Fixture::new();
    fx.ok(&["new", "feat/gone", "--purpose", "will vanish"]);
    fs::remove_dir_all(fx.worktree_path("feat-gone")).unwrap();
    let out = fx.ok(&["prune"]);
    assert!(out.contains("dropped 1 orphaned metadata entry"), "{out}");
    assert!(!fx.meta().contains("will vanish"));
    let v = json(&fx.ok(&["list", "--json"]));
    assert_eq!(v.as_array().unwrap().len(), 1);
}

#[test]
fn init_outputs_shell_functions() {
    let fx = Fixture::new();
    for shell in ["zsh", "bash", "fish"] {
        let out = fx.ok(&["init", shell]);
        assert!(out.contains("--cd-file"), "{shell}: {out}");
    }
    assert!(fx.ok(&["init", "zsh"]).contains("wt()"));
    assert!(fx.ok(&["init", "fish"]).contains("function wt"));
    fx.fails(&["init", "powershell"]);
}

#[test]
fn completions_are_generated() {
    let fx = Fixture::new();
    let out = fx.ok(&["completions", "zsh"]);
    assert!(out.contains("#compdef wt"), "{out}");
}

#[test]
fn config_default_parses_and_path() {
    let fx = Fixture::new();
    let default = fx.ok(&["config", "--default"]);
    let file = fx.base.join("custom.toml");
    fs::write(&file, &default).unwrap();
    let effective = fx.ok(&["config", "--config", file.to_str().unwrap()]);
    assert!(effective.contains("worktree_path"), "{effective}");
    assert_eq!(
        fx.ok(&["config", "--path", "--config", file.to_str().unwrap()])
            .trim(),
        file.display().to_string()
    );
    // Without --config the WT_CONFIG location is reported.
    assert_eq!(
        fx.ok(&["config", "--path"]).trim(),
        fx.base.join("wt-config.toml").display().to_string()
    );
    // A broken config is reported as an error.
    fs::write(&file, "no_such_key = 1\n").unwrap();
    let err = fx.fails(&["list", "--config", file.to_str().unwrap()]);
    assert!(err.starts_with("wt: error:"), "{err}");
}

#[test]
fn not_a_repo_is_an_error() {
    let fx = Fixture::new();
    let outside = fx.base.join("outside");
    fs::create_dir(&outside).unwrap();
    let out = fx.wt_in(&outside, &["list"]);
    assert!(!out.status.success());
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.starts_with("wt: error:"), "{err}");
}

// ------------------------------------------------------- merge / clean / PRs

impl Fixture {
    /// Commits made by `wt` itself (merge commits, `--commit`) need an
    /// identity in the git config the binary sees.
    fn with_identity(self) -> Self {
        fs::write(
            self.base.join("gitconfig"),
            "[user]\n\tname = t\n\temail = t@t\n[commit]\n\tgpgsign = false\n",
        )
        .unwrap();
        self
    }

    fn git_in(&self, dir: &Path, args: &[&str]) -> String {
        let mut cmd = Command::new("git");
        cmd.args(args).current_dir(dir);
        self.env(&mut cmd);
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }
}

#[test]
fn push_without_remote_fails() {
    let fx = Fixture::new();
    let err = fx.fails(&["push"]);
    assert!(err.contains("no remote to push to"), "{err}");
}

#[test]
fn push_refuses_a_worktree_without_checkout() {
    let fx = Fixture::new();
    fx.ok(&["new", "feat/gone"]);
    fs::remove_dir_all(fx.worktree_path("feat-gone")).unwrap();
    let err = fx.fails(&["push", "feat/gone"]);
    assert!(err.contains("there is no checkout here"), "{err}");
}

#[test]
fn diff_lists_changed_entities_as_text_and_json() {
    let fx = Fixture::new();
    fs::write(fx.repo.join("lib.rs"), "fn keep() -> u32 {\n    1\n}\n").unwrap();
    fx.git(&["add", "."]);
    fx.git(&["commit", "-q", "-m", "lib"]);
    fx.ok(&["new", "feat/x"]);
    let wt = fx.worktree_path("feat-x");
    fs::write(
        wt.join("lib.rs"),
        "fn keep() -> u32 {\n    2\n}\n\nfn fresh() -> bool {\n    true\n}\n",
    )
    .unwrap();
    fs::write(wt.join("notes.bin"), [0u8, 1, 2]).unwrap();

    let out = fx.ok(&["diff", "feat/x"]);
    assert!(out.contains("feat/x: 2 entities vs main (+1 ~1)"), "{out}");
    assert!(out.contains("notes.bin  (untracked · binary)"), "{out}");
    assert!(out.contains("lib.rs\n"), "{out}");
    assert!(out.contains("  ~ function keep  L1–3"), "{out}");
    assert!(out.contains("  + function fresh"), "{out}");

    let v = json(&fx.ok(&["diff", "feat/x", "--json"]));
    assert_eq!(v["worktree"], "feat/x");
    assert_eq!(v["base"], "main");
    assert_eq!(v["entities"][0]["name"], "keep");
    assert_eq!(v["entities"][0]["change"], "modified");
    assert_eq!(v["entities"][0]["lines"], serde_json::json!([1, 3]));
    assert_eq!(v["entities"][1]["old_lines"], serde_json::Value::Null);
    let bin = v["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == "notes.bin")
        .unwrap();
    assert_eq!(bin["untracked"], true);
    assert_eq!(bin["not_analysed"], "binary");

    let out = fx.ok(&["diff", "main"]);
    assert!(out.contains("no entity-level changes vs main"), "{out}");

    let err = fx.fails(&["diff", "feat/x", "--base", "nosuchref"]);
    assert!(err.contains("nosuchref"), "{err}");
}

#[test]
fn push_publishes_the_named_worktree() {
    let fx = Fixture::new().with_identity();
    let origin = fx.base.join("origin.git");
    let origin = origin.to_str().unwrap();
    fx.git(&["init", "-q", "--bare", origin]);
    fx.git(&["remote", "add", "origin", origin]);
    fx.ok(&["new", "feat/p"]);
    let wt = fx.worktree_path("feat-p");
    fs::write(wt.join("p.txt"), "p\n").unwrap();
    fx.git_in(&wt, &["add", "."]);
    fx.git_in(&wt, &["commit", "-q", "-m", "p"]);

    let out = fx.ok(&["push", "feat/p"]);
    assert!(out.contains("feat/p: published feat/p to origin"), "{out}");
    assert_eq!(
        fx.git_in(&wt, &["rev-parse", "origin/feat/p"]),
        fx.git_in(&wt, &["rev-parse", "HEAD"])
    );
    let out = fx.wt_in(&wt, &["push"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("already up to date"), "{stdout}");
}

#[test]
fn merge_then_clean_in_a_local_only_repo() {
    let fx = Fixture::new().with_identity();
    fx.ok(&["new", "feat/x", "--purpose", "Add the feature"]);
    let wt = fx.worktree_path("feat-x");
    fs::write(wt.join("feature.txt"), "new\n").unwrap();

    let err = fx.fails(&["merge", "feat/x"]);
    assert!(
        err.contains("uncommitted changes") && err.contains("--commit"),
        "{err}"
    );

    let out = fx.ok(&["merge", "feat/x", "--commit"]);
    assert!(
        out.contains("Committed the uncommitted changes in feat/x: Add the feature"),
        "{out}"
    );
    assert!(
        out.contains("Merged feat/x into main (1 commit, merge)"),
        "{out}"
    );
    assert!(fx.repo.join("feature.txt").exists());
    assert_eq!(
        fx.git(&["log", "--format=%s", "-1"]),
        "Merge feat/x: Add the feature\n"
    );
    assert_eq!(
        fx.git(&["log", "--format=%s", "-1", "HEAD^2"]),
        "Add the feature\n",
        "the merged branch carries the committed changes"
    );
    let meta = fx.meta();
    assert!(
        meta.contains("state = \"done\"") && meta.contains("[worktrees.feat-x.merged]"),
        "{meta}"
    );
    assert!(fx.ok(&["show", "feat/x"]).contains("merged   into main"));

    let dry = fx.ok(&["clean", "--dry-run"]);
    assert!(
        dry.contains("would remove") && dry.contains("feat/x  (merged into main)"),
        "{dry}"
    );
    assert!(wt.exists());

    let out = fx.ok(&["clean"]);
    assert!(
        out.contains("Removed 1 merged worktree and branch"),
        "{out}"
    );
    assert!(!wt.exists());
    assert!(!fx.git(&["branch", "--list", "feat/x"]).contains("feat/x"));
    assert!(!fx.meta().contains("feat-x"));
    assert!(fx.ok(&["clean"]).contains("No merged worktrees"));
}

#[test]
fn merge_conflict_is_rolled_back_and_squash_from_inside_the_worktree() {
    let fx = Fixture::new().with_identity();
    fx.ok(&["new", "feat/c"]);
    let wt = fx.worktree_path("feat-c");
    fs::write(wt.join("README"), "theirs\n").unwrap();
    fx.git_in(&wt, &["commit", "-qam", "change readme"]);
    fs::write(fx.repo.join("README"), "ours\n").unwrap();
    fx.git(&["commit", "-qam", "main changes readme"]);

    let err = fx.fails(&["merge", "feat/c"]);
    assert!(
        err.contains("merge conflicts in README") && err.contains("nothing changed"),
        "{err}"
    );
    assert_eq!(
        fs::read_to_string(fx.repo.join("README")).unwrap(),
        "ours\n"
    );
    assert_eq!(fx.git(&["status", "--porcelain"]), "");
    assert!(!fx.meta().contains("merged"), "nothing recorded");

    // Resolve on the branch, then squash it in from inside the worktree.
    fs::write(wt.join("README"), "ours\n").unwrap();
    fs::write(wt.join("other.txt"), "x\n").unwrap();
    fx.git_in(&wt, &["add", "."]);
    fx.git_in(&wt, &["commit", "-qm", "align"]);
    let out = fx.wt_in(
        &wt,
        &["merge", "--style", "squash", "-m", "Squashed feature"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fx.git(&["log", "--format=%s", "-1"]), "Squashed feature\n");
    assert!(fx.repo.join("other.txt").exists());

    // The squash left no ancestry, but the recorded head still allows cleanup.
    assert!(fx.ok(&["clean"]).contains("Removed 1"));
    assert!(!wt.exists());
}

#[test]
fn merge_into_a_chosen_worktree_and_refusals() {
    let fx = Fixture::new().with_identity();
    fx.ok(&["new", "integration"]);
    fx.ok(&["new", "feat/y"]);
    let y = fx.worktree_path("feat-y");
    fs::write(y.join("y.txt"), "y\n").unwrap();
    fx.git_in(&y, &["add", "."]);
    fx.git_in(&y, &["commit", "-qm", "y"]);

    let out = fx.ok(&["merge", "feat/y", "--into", "integration", "--style", "ff"]);
    assert!(
        out.contains("Merged feat/y into integration (1 commit, ff)"),
        "{out}"
    );
    assert!(fx.worktree_path("integration").join("y.txt").exists());
    assert!(!fx.repo.join("y.txt").exists(), "main untouched");

    // Bringing a branch up to date from main does not mark main as done.
    fs::write(fx.repo.join("m.txt"), "m\n").unwrap();
    fx.git(&["add", "."]);
    fx.git(&["commit", "-qm", "main moves"]);
    let out = fx.ok(&["merge", "main", "--into", "integration"]);
    assert!(out.contains("Merged main into integration"), "{out}");
    assert!(!out.contains("is now done"), "{out}");
    assert!(
        !fx.meta().contains("[main]\nstate = \"done\""),
        "{}",
        fx.meta()
    );

    let err = fx.fails(&["merge", "feat/y", "--into", "feat/y"]);
    assert!(err.contains("cannot merge into feat/y"), "{err}");
    let err = fx.fails(&["merge", "feat/y", "--into", "integration"]);
    assert!(err.contains("nothing to merge"), "{err}");
    let err = fx.fails(&["merge", "feat/y", "--style", "rebase"]);
    assert!(err.contains("unknown merge style"), "{err}");
}

/// A fake `gh` on `PATH` answering `pr list` from a JSON file.
fn fake_gh(fx: &Fixture, prs_json: &str) -> String {
    let bin = fx.base.join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::write(fx.base.join("prs.json"), prs_json).unwrap();
    let script = bin.join("gh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nif [ \"$1 $2\" = \"pr list\" ]; then cat '{}'; exit 0; fi\necho \"unexpected gh $*\" >&2; exit 1\n",
            fx.base.join("prs.json").display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

#[test]
fn prs_from_gh_in_list_show_and_clean() {
    let fx = Fixture::new().with_identity();
    let remote = fx.base.join("remote.git");
    fx.git(&["init", "-q", "--bare", remote.to_str().unwrap()]);
    fx.git(&["remote", "add", "origin", remote.to_str().unwrap()]);
    fx.ok(&["new", "feat/pr"]);
    let wt = fx.worktree_path("feat-pr");
    let head = fx.git_in(&wt, &["rev-parse", "HEAD"]).trim().to_owned();
    let path = fake_gh(
        &fx,
        &format!(
            r#"[{{"number": 31, "title": "Ship it", "url": "https://github.com/o/r/pull/31",
                 "state": "MERGED", "isDraft": false, "reviewDecision": "APPROVED",
                 "headRefName": "feat/pr", "headRefOid": "{head}", "isCrossRepository": false,
                 "statusCheckRollup": []}}]"#
        ),
    );
    let run = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_wt"));
        cmd.args(args).current_dir(&fx.repo);
        fx.env(&mut cmd);
        cmd.env("PATH", &path);
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    let list = json(&run(&["list", "--json", "--prs"]));
    let item = list
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["branch"] == "feat/pr")
        .unwrap();
    assert_eq!(item["pr"]["number"], 31);
    assert_eq!(item["pr"]["state"], "merged");
    let plain = json(&fx.ok(&["list", "--json"]));
    assert!(plain[0].get("pr").is_none(), "PRs only with --prs");
    assert!(run(&["list", "--prs"]).contains("[PR #31 merged]"));

    let show = run(&["show", "feat/pr"]);
    assert!(
        show.contains("pr       #31 merged  https://github.com/o/r/pull/31"),
        "{show}"
    );
    assert!(
        show.contains("suggested state: done (PR #31 merged)"),
        "{show}"
    );

    let out = run(&["clean"]);
    assert!(out.contains("feat/pr  (PR #31 merged)"), "{out}");
    assert!(!wt.exists());
}

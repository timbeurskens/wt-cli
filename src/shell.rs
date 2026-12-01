//! Shell integration snippets printed by `wt init <shell>`.
//!
//! The function wraps the binary: it creates a temp file, runs
//! `command wt --cd-file <tmp> "$@"`, and if the file is non-empty after
//! exit, `cd`s into the directory it contains, then removes the temp file.
//! The binary writes the chosen worktree path into the cd-file when the
//! user presses Enter in the TUI, and for `wt new`/`wt go` subcommands.

/// Supported shells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Shell {
    Zsh,
    Bash,
    Fish,
}

/// Body shared by the POSIX-family shells (bash and zsh).
macro_rules! posix_function {
    () => {
        r#"wt() {
    local __wt_cd_file __wt_status __wt_dir
    __wt_cd_file="$(mktemp "${TMPDIR:-/tmp}/wt-cd.XXXXXX")" || return
    command wt --cd-file "$__wt_cd_file" "$@"
    __wt_status=$?
    if [ -s "$__wt_cd_file" ]; then
        __wt_dir="$(cat -- "$__wt_cd_file")"
        if [ -d "$__wt_dir" ]; then
            builtin cd -- "$__wt_dir" || __wt_status=$?
        fi
    fi
    command rm -f -- "$__wt_cd_file"
    return "$__wt_status"
}
"#
    };
}

const ZSH: &str = concat!(
    "# wt shell integration for zsh. Add to ~/.zshrc:\n",
    "#   eval \"$(wt init zsh)\"\n",
    posix_function!()
);

const BASH: &str = concat!(
    "# wt shell integration for bash. Add to ~/.bashrc:\n",
    "#   eval \"$(wt init bash)\"\n",
    posix_function!()
);

const FISH: &str = r#"# wt shell integration for fish. Add to ~/.config/fish/config.fish:
#   wt init fish | source
function wt --description 'git worktree manager (cds into the chosen worktree)'
    set -l __wt_tmpdir /tmp
    set -q TMPDIR; and set __wt_tmpdir $TMPDIR
    set -l __wt_cd_file (command mktemp "$__wt_tmpdir/wt-cd.XXXXXX"); or return
    command wt --cd-file $__wt_cd_file $argv
    set -l __wt_status $status
    if test -s "$__wt_cd_file"
        set -l __wt_dir (command cat -- $__wt_cd_file | string collect)
        if test -d "$__wt_dir"
            cd $__wt_dir; or set __wt_status $status
        end
    end
    command rm -f -- $__wt_cd_file
    return $__wt_status
end
"#;

/// Shell function source for `shell`. The wrapper function is named `wt`
/// and must preserve the binary's exit status.
pub fn init_script(shell: Shell) -> &'static str {
    match shell {
        Shell::Zsh => ZSH,
        Shell::Bash => BASH,
        Shell::Fish => FISH,
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::*;

    const ALL: [Shell; 3] = [Shell::Zsh, Shell::Bash, Shell::Fish];

    /// Program name and syntax-check flag for `shell`.
    fn checker(shell: Shell) -> (&'static str, &'static str) {
        match shell {
            Shell::Zsh => ("zsh", "-n"),
            Shell::Bash => ("bash", "-n"),
            Shell::Fish => ("fish", "--no-execute"),
        }
    }

    /// Whether `program` can be spawned (skips tests gracefully otherwise).
    fn available(program: &str) -> bool {
        Command::new(program)
            .arg("-c")
            .arg("exit 0")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    #[test]
    fn scripts_define_wrapper_with_cd_file() {
        for shell in ALL {
            let script = init_script(shell);
            assert!(!script.trim().is_empty(), "{shell:?}");
            assert!(script.contains("--cd-file"), "{shell:?}");
            assert!(script.contains("command wt"), "{shell:?}");
            assert!(script.contains("mktemp"), "{shell:?}");
            assert!(script.contains("rm -f"), "{shell:?}");
            assert!(
                script.contains("function wt") || script.contains("wt() {"),
                "{shell:?}"
            );
        }
    }

    #[test]
    fn scripts_pass_syntax_check() {
        let dir = tempfile::tempdir().unwrap();
        for shell in ALL {
            let (program, flag) = checker(shell);
            if !available(program) {
                eprintln!("skipping {program}: not installed");
                continue;
            }
            let file = dir.path().join(format!("init.{program}"));
            std::fs::write(&file, init_script(shell)).unwrap();
            let out = Command::new(program).arg(flag).arg(&file).output().unwrap();
            assert!(
                out.status.success(),
                "{program} rejected script: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    /// Install a fake `wt` binary that records its cd-file path, writes
    /// `$WT_TEST_TARGET` into it and exits with status 3.
    fn fake_wt(bin: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let script = "#!/bin/sh\n\
            [ \"$1\" = --cd-file ] || exit 99\n\
            printf '%s\\n' \"$WT_TEST_TARGET\" > \"$2\"\n\
            printf '%s' \"$2\" > \"$WT_TEST_RECORD\"\n\
            exit 3\n";
        let path = bin.join("wt");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Source the init script in `shell`, call `wt go x`, and return
    /// `(exit status, final working dir, cd-file path)`.
    fn run_wrapper(shell: Shell, target: &str) -> Option<(String, PathBuf, PathBuf)> {
        let (program, _) = checker(shell);
        if !available(program) {
            eprintln!("skipping {program}: not installed");
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        fake_wt(&bin);
        let init = dir.path().join("init");
        std::fs::write(&init, init_script(shell)).unwrap();
        let record = dir.path().join("record");
        let body = match shell {
            Shell::Fish => "source $WT_TEST_INIT; wt go x; echo $status; pwd",
            Shell::Zsh | Shell::Bash => ". \"$WT_TEST_INIT\"; wt go x; echo $?; pwd",
        };
        let path_var = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let out = Command::new(program)
            .arg("-c")
            .arg(body)
            .current_dir(dir.path())
            .env("PATH", path_var)
            .env("TMPDIR", dir.path())
            .env("WT_TEST_INIT", &init)
            .env("WT_TEST_TARGET", target)
            .env("WT_TEST_RECORD", &record)
            .output()
            .unwrap();
        let stdout = String::from_utf8(out.stdout).unwrap();
        let mut lines = stdout.lines();
        let status = lines.next().unwrap_or_default().to_owned();
        let pwd = PathBuf::from(lines.next().unwrap_or_default());
        let cd_file = PathBuf::from(std::fs::read_to_string(&record).unwrap());
        assert!(
            cd_file.starts_with(dir.path()),
            "cd-file not in TMPDIR: {cd_file:?}"
        );
        Some((status, pwd.canonicalize().unwrap_or(pwd), cd_file))
    }

    #[test]
    fn wrapper_cds_preserves_status_and_cleans_up() {
        let target = tempfile::tempdir().unwrap();
        let target_str = target.path().to_str().unwrap();
        for shell in ALL {
            let Some((status, pwd, cd_file)) = run_wrapper(shell, target_str) else {
                continue;
            };
            assert_eq!(status, "3", "{shell:?}");
            assert_eq!(pwd, target.path().canonicalize().unwrap(), "{shell:?}");
            assert!(!cd_file.exists(), "{shell:?}: temp file left behind");
        }
    }

    #[test]
    fn wrapper_ignores_non_directory_target() {
        for shell in ALL {
            let Some((status, pwd, cd_file)) = run_wrapper(shell, "/definitely/not/a/dir") else {
                continue;
            };
            assert_eq!(status, "3", "{shell:?}");
            assert_ne!(pwd, PathBuf::from("/definitely/not/a/dir"), "{shell:?}");
            assert!(!cd_file.exists(), "{shell:?}: temp file left behind");
        }
    }
}

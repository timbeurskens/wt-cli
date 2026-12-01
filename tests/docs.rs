//! Keeps README.md in sync with the key bindings and the CLI definition.

use clap::CommandFactory;
use wt::app::BINDINGS;
use wt::cli::Cli;

fn readme() -> String {
    std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/README.md")).expect("README.md")
}

#[test]
fn readme_lists_every_key_binding() {
    let readme = readme();
    let keys = readme
        .split("## TUI keys")
        .nth(1)
        .and_then(|rest| rest.split("\n## ").next())
        .expect("README has a '## TUI keys' section");
    for binding in BINDINGS {
        for token in binding.keys.split(" / ") {
            assert!(
                keys.contains(&format!("`{token}`")),
                "README keys table lacks `{token}` ({:?})",
                binding.action
            );
        }
        assert!(
            keys.contains(&format!("**{}**", binding.group)),
            "README keys table lacks group {}",
            binding.group
        );
    }
}

#[test]
fn readme_documents_every_subcommand_and_global_flag() {
    let readme = readme();
    let cli = Cli::command();
    for sub in cli.get_subcommands() {
        let name = sub.get_name();
        if name == "help" {
            continue;
        }
        assert!(
            readme.contains(&format!("`wt {name}")),
            "README does not document `wt {name}`"
        );
        for arg in sub.get_arguments() {
            if let Some(long) = arg.get_long()
                && !arg.is_global_set()
            {
                assert!(
                    readme.contains(&format!("--{long}")),
                    "README does not mention `wt {name} --{long}`"
                );
            }
        }
    }
    for flag in ["-C <dir>", "--cd-file", "--config"] {
        assert!(readme.contains(flag), "README lacks global {flag}");
    }
}

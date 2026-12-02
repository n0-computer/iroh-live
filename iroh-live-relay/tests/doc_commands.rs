//! Checks that every relay command in a shell block of the docs parses.
//!
//! The `doc_commands` test of `iroh-live-cli` checks every other command, and
//! leaves these to this test, which links the relay's [`Config`]. Both share
//! the scan by including its file.

// The docs assume Linux-only sources such as `rpicam`, so their commands are checked on Linux.
#![cfg(target_os = "linux")]

use std::path::Path;

use clap::Parser;
use iroh_live_relay::Config;

#[path = "../../iroh-live-cli/src/doc_commands/scan.rs"]
mod scan;

/// The relay's command line, as its binary flattens it.
#[derive(Debug, Parser)]
struct Cli {
    #[command(flatten)]
    relay: Config,
}

#[test]
fn every_relay_command_in_the_docs_parses() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let (mut parsed, mut failures) = (0, Vec::new());
    let key = iroh::SecretKey::generate().public().to_string();
    for page in scan::shell_lines(&root) {
        for words in page.commands.iter().flatten() {
            let Some((scan::Program::Relay, args)) = scan::program_args(words) else {
                continue;
            };
            // A placeholder for a public key, as `irl key` prints it.
            let args: Vec<String> = args
                .into_iter()
                .map(|arg| {
                    if arg.starts_with('<') && arg.ends_with("_KEY>") {
                        key.clone()
                    } else {
                        arg
                    }
                })
                .collect();
            match Cli::try_parse_from(&args) {
                Ok(_) => parsed += 1,
                Err(err) => failures.push(format!(
                    "{}:{}: `{}`\n    {}",
                    page.file.display(),
                    page.line,
                    page.text,
                    err.to_string().lines().next().unwrap_or("")
                )),
            }
        }
    }
    assert!(parsed > 0, "found no relay commands");
    assert!(
        failures.is_empty(),
        "{} relay commands in the docs do not parse:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

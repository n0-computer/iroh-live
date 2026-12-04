//! Checks that every relay command in a shell block of the docs parses, and sets the access.
//!
//! The `doc_commands` test of `iroh-live-cli` checks every other command, and
//! leaves these to this test, which links the relay's [`Config`]. Both share
//! the scan by including its file.

// The docs assume Linux-only sources such as `rpicam`, so their commands are checked on Linux.
#![cfg(target_os = "linux")]

use std::path::Path;

use clap::Parser;
use iroh_live_relay::{Config, OwnPaths};

#[path = "../../iroh-live-cli/src/doc_commands/scan.rs"]
mod scan;

/// The relay's command line, as its binary flattens it.
#[derive(Debug, Parser)]
struct Cli {
    #[command(flatten)]
    relay: Config,
}

/// Reports whether `config` sets the access, without which the relay refuses to start.
///
/// A config file named on the command line is taken to set it.
fn sets_access(config: &Config) -> bool {
    let auth = &config.auth;
    config.config_file.is_some()
        || auth.open
        || auth.key.is_some()
        || auth.url.is_some()
        || auth.own_paths != OwnPaths::None
        || !auth.public.publish.is_empty()
        || !auth.public.subscribe.is_empty()
        || !auth.rcan.principals.is_empty()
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
            let failure = match Cli::try_parse_from(&args) {
                Ok(cli) if sets_access(&cli.relay) => {
                    parsed += 1;
                    continue;
                }
                Ok(_) => "no access setting, so the relay refuses to start".to_owned(),
                Err(err) => err.to_string().lines().next().unwrap_or("").to_owned(),
            };
            failures.push(format!(
                "{}:{}: `{}`\n    {failure}",
                page.file.display(),
                page.line,
                page.text,
            ));
        }
    }
    assert!(parsed > 0, "found no relay commands");
    assert!(
        failures.is_empty(),
        "{} relay commands in the docs do not parse or set no access:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

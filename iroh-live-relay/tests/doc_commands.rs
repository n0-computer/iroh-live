//! Checks that every relay command in a shell block of the docs parses, and passes the relay's access check.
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
    #[arg(long = "config")]
    config: Option<std::path::PathBuf>,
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
            // The relay's own check, so a command it would refuse to start with fails here.
            // A command with `--config` takes its settings from a file the docs
            // show, which the relay's unit tests parse.
            let failure = match Cli::try_parse_from(&args) {
                Ok(cli) if cli.config.is_some() => {
                    parsed += 1;
                    continue;
                }
                Ok(cli) => match cli.relay.validate() {
                    Ok(()) => {
                        parsed += 1;
                        continue;
                    }
                    Err(err) => format!("the relay refuses to start: {err:#}"),
                },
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
        "{} relay commands in the docs do not parse or would not start:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

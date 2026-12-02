//! Checks that every `irl` command in a shell block of `docs/` parses.
//!
//! A reader copies these commands, so a renamed flag or subcommand must fail
//! here before it fails at the reader. Inline code in prose is often partial
//! on purpose and is not checked.

use std::path::{Path, PathBuf};

use clap::Parser;

use crate::{Cli, Command, args::CaptureArgs, rendition};

/// Collects the Markdown files under `dir`, recursively.
fn markdown_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("the docs directory reads") {
        let path = entry.expect("a directory entry").path();
        if path.is_dir() {
            markdown_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "md") {
            out.push(path);
        }
    }
}

/// Returns each line of a `sh`, `bash`, `shell` or `console` block with its
/// line number, `\` continuations joined and a `$ ` prompt removed.
fn shell_lines(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut lang: Option<&str> = None;
    let (mut pending, mut start) = (String::new(), 0);
    for (i, line) in text.lines().enumerate() {
        let line = line.trim_start();
        if let Some(info) = line.strip_prefix("```") {
            lang = match lang {
                None => Some(info.split([',', ' ']).next().unwrap_or("")),
                Some(_) => None,
            };
            continue;
        }
        if !matches!(lang, Some("sh" | "bash" | "shell" | "console")) {
            continue;
        }
        if pending.is_empty() {
            start = i + 1;
        }
        let body = line.strip_prefix("$ ").unwrap_or(line);
        match body.strip_suffix('\\') {
            Some(head) => {
                pending.push_str(head);
                pending.push(' ');
            }
            None => {
                pending.push_str(body);
                out.push((start, std::mem::take(&mut pending)));
            }
        }
    }
    out
}

/// Splits a shell line into the words of its `irl` command, if it has one.
///
/// Leading `VAR=value` words go, and a pipe, list or redirect ends the
/// command. `shlex` drops `# ...` comments.
fn irl_words(line: &str) -> Option<Vec<String>> {
    let mut words = shlex::split(line)?;
    let is_env = |word: &String| {
        word.split_once('=').is_some_and(|(key, _)| {
            !key.is_empty() && key.chars().all(|c| c.is_ascii_uppercase() || c == '_')
        })
    };
    let env = words.iter().take_while(|word| is_env(word)).count();
    words.drain(..env);
    if words.first().map(String::as_str) != Some("irl") {
        return None;
    }
    if let Some(end) = words
        .iter()
        .position(|word| matches!(word.as_str(), "|" | "&&" | "||" | ";" | ">" | "&"))
    {
        words.truncate(end);
    }
    Some(words)
}

/// Checks what clap leaves to the command: the `--renditions` rungs and the
/// encoding flags.
fn check_capture(cli: &Cli) -> n0_error::Result<()> {
    let capture: &CaptureArgs = match &cli.command {
        Command::Publish(args) => &args.capture,
        Command::Call(args) => &args.capture,
        Command::Room(args) => &args.capture,
        _ => return Ok(()),
    };
    for spec in &capture.renditions {
        rendition::rung(spec)?;
    }
    capture.reencodes()?;
    Ok(())
}

#[test]
fn every_irl_command_in_the_docs_parses() {
    let ticket = iroh_live::layout::LiveLayout::default()
        .ticket(iroh::SecretKey::generate().public(), "hello")
        .expect("a valid ticket")
        .to_string();
    let room = iroh_live::rooms::RoomTicket::generate().to_string();
    let endpoint_id = iroh::SecretKey::generate().public().to_string();

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    markdown_files(&root.join("docs"), &mut files);
    files.sort();

    let (mut parsed, mut failures) = (0, Vec::new());
    for file in &files {
        let text = std::fs::read_to_string(file).expect("the page reads");
        let file = file.strip_prefix(&root).unwrap_or(file).display();
        for (line, command) in shell_lines(&text) {
            let Some(words) = irl_words(&command) else {
                if shlex::split(&command).is_none() && command.contains("irl ") {
                    failures.push(format!("{file}:{line}: `{command}`\n    unbalanced quotes"));
                }
                continue;
            };
            // Placeholders get real values. An unknown one fails, so a new
            // placeholder is added here on purpose.
            let is_room = words.get(1).map(String::as_str) == Some("room");
            let words: Vec<String> = words
                .into_iter()
                .map(|word| match word.as_str() {
                    "<TICKET>" if is_room => room.clone(),
                    "<TICKET>" => ticket.clone(),
                    "<RELAY_ENDPOINT_ID>" => endpoint_id.clone(),
                    "<NAME>" => "720p".into(),
                    _ => word.replace("<id>", "0"),
                })
                .collect();
            let result = match words.iter().find(|w| w.contains('<') && w.contains('>')) {
                Some(word) => Err(format!("unknown placeholder {word}")),
                None => match Cli::try_parse_from(&words) {
                    Ok(cli) => check_capture(&cli).map_err(|err| err.to_string()),
                    Err(err) => match err.kind() {
                        clap::error::ErrorKind::DisplayHelp
                        | clap::error::ErrorKind::DisplayVersion => Ok(()),
                        _ => Err(err.to_string().lines().next().unwrap_or("").to_string()),
                    },
                },
            };
            match result {
                Ok(()) => parsed += 1,
                Err(err) => failures.push(format!("{file}:{line}: `{command}`\n    {err}")),
            }
        }
    }
    assert!(parsed > 0, "found no `irl` commands under docs/");
    assert!(
        failures.is_empty(),
        "{} of {} `irl` commands in docs/ do not parse:\n{}",
        failures.len(),
        parsed + failures.len(),
        failures.join("\n")
    );
    println!("{parsed} `irl` commands in docs/ parse");
}

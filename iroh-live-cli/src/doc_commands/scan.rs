//! Finds the commands in the shell blocks of the docs, the site and the READMEs.
//!
//! `iroh-live-relay`'s `doc_commands` test includes this file by path to parse
//! the media relay's commands, so it depends only on `std` and `shlex`.

use std::path::{Path, PathBuf};

/// A shell line in a Markdown file, split into its commands.
#[derive(Debug)]
pub(crate) struct ShellLine {
    /// The file, relative to the repository root.
    pub(crate) file: PathBuf,
    /// The line the shell line starts at, counted from 1.
    pub(crate) line: usize,
    /// The line as written, with `\` continuations joined.
    pub(crate) text: String,
    /// The words of each command, or `None` if the quotes do not balance.
    pub(crate) commands: Option<Vec<Vec<String>>>,
}

/// A program whose arguments a test parses with its clap definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Program {
    Irl,
    Relay,
}

/// Returns every shell line in `docs/`, `site/` and the `README.md` files under `root`.
pub(crate) fn shell_lines(root: &Path) -> Vec<ShellLine> {
    let mut out = Vec::new();
    for file in markdown_files(root) {
        let text = std::fs::read_to_string(root.join(&file)).expect("the page reads");
        for (line, text) in block_lines(&text) {
            let commands = split_commands(&text);
            out.push(ShellLine {
                file: file.clone(),
                line,
                text,
                commands,
            });
        }
    }
    out
}

/// Returns the program a command runs, with its arguments after the program name.
///
/// This covers a call by name or path, and `cargo run -p <package> -- <args>`.
pub(crate) fn program_args(words: &[String]) -> Option<(Program, Vec<String>)> {
    let by_name = |name: &str| match name.rsplit('/').next() {
        Some("irl" | "iroh-live-cli") => Some(Program::Irl),
        Some("iroh-live-relay") => Some(Program::Relay),
        _ => None,
    };
    if let Some(program) = by_name(words.first()?) {
        return Some((program, words.to_vec()));
    }
    if words.get(..2)? != ["cargo", "run"] {
        return None;
    }
    let split = words.iter().position(|word| word == "--");
    let flags = &words[..split.unwrap_or(words.len())];
    let package = flags
        .windows(2)
        .find(|pair| pair[0] == "-p" || pair[0] == "--package")
        .map(|pair| pair[1].as_str())?;
    let program = by_name(package)?;
    let rest = split.map_or(&[][..], |split| &words[split + 1..]);
    Some((
        program,
        std::iter::once(package.to_string())
            .chain(rest.iter().cloned())
            .collect(),
    ))
}

/// Returns the pages to scan, as paths relative to `root`, sorted.
///
/// git lists the files it tracks or does not ignore, so the ignore rules
/// leave out build output, dependencies and local notes.
fn markdown_files(root: &Path) -> Vec<PathBuf> {
    let output = std::process::Command::new("git")
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .args(["--", "*.md"])
        .current_dir(root)
        .output()
        .expect("git ls-files runs");
    assert!(output.status.success(), "git ls-files failed");
    let mut files: Vec<PathBuf> = String::from_utf8(output.stdout)
        .expect("the file names are UTF-8")
        .split('\0')
        .map(PathBuf::from)
        .filter(|file| {
            file.ends_with("README.md") || file.starts_with("docs") || file.starts_with("site")
        })
        // A tracked file that was deleted in the worktree is still listed.
        .filter(|file| root.join(file).is_file())
        .collect();
    files.sort();
    files.dedup();
    files
}

/// Returns each line of a `sh`, `bash`, `shell` or `console` block with its
/// line number, `\` continuations joined and a `$ ` prompt removed.
///
/// In a `console` block only the lines with a prompt are commands.
fn block_lines(text: &str) -> Vec<(usize, String)> {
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
        let body = match line.strip_prefix("$ ") {
            Some(body) => body,
            None if lang == Some("console") && pending.is_empty() => continue,
            None => line,
        };
        if pending.is_empty() {
            start = i + 1;
        }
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

/// Splits a shell line into the words of its commands.
///
/// A pipe or a list separates commands, and a redirect ends one. Leading
/// `VAR=value` words and `sudo` go. `shlex` drops `# ...` comments, and
/// returns `None` for unbalanced quotes.
fn split_commands(line: &str) -> Option<Vec<Vec<String>>> {
    let words = shlex::split(line)?;
    let is_env = |word: &String| {
        word.split_once('=').is_some_and(|(key, _)| {
            !key.is_empty() && key.chars().all(|c| c.is_ascii_uppercase() || c == '_')
        })
    };
    let commands = words
        .split(|word| matches!(word.as_str(), "|" | "&&" | "||" | ";" | "&"))
        .map(|command| {
            let end = command
                .iter()
                .position(|word| {
                    matches!(word.as_str(), "<" | "2>" | "&>" | "2>&1") || word.starts_with('>')
                })
                .unwrap_or(command.len());
            let skip = command[..end]
                .iter()
                .take_while(|word| is_env(word) || *word == "sudo")
                .count();
            command[skip..end].to_vec()
        })
        .filter(|command| !command.is_empty())
        .collect();
    Some(commands)
}

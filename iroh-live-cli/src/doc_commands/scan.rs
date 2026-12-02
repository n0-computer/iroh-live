//! Finds the commands in the shell blocks of the docs, the site and the READMEs.
//!
//! `iroh-live-relay`'s `doc_commands` test includes this file by path to parse
//! the media relay's commands, so it depends only on `std` and `shlex`.

use std::path::{Path, PathBuf};

/// Directories the scan skips: build output, dependencies, and the ignored
/// local ones at the repository root.
const SKIP_DIRS: &str = "target node_modules build dist plans SANDBOX logs test-media";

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
    let mut files = Vec::new();
    markdown_files(root, root, &mut files);
    files.sort();
    let mut out = Vec::new();
    for file in files {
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

/// Collects the pages to scan under `dir`, as paths relative to `root`.
fn markdown_files(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("the directory reads") {
        let path = entry.expect("a directory entry").path();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        let relative = path.strip_prefix(root).expect("a path under the root");
        if path.is_dir() {
            if !name.starts_with('.') && !SKIP_DIRS.split(' ').any(|skip| skip == name) {
                markdown_files(root, &path, out);
            }
        } else if name == "README.md"
            || (name.ends_with(".md")
                && (relative.starts_with("docs") || relative.starts_with("site")))
        {
            out.push(relative.to_path_buf());
        }
    }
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

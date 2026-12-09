//! Checks every command in a shell block of the docs, the site and the READMEs.
//!
//! A reader copies these commands, so a renamed flag, example or feature must
//! fail here before it fails at the reader. Inline code in prose is often
//! partial on purpose and is not checked.
//!
//! An `irl` command parses with [`Cli`]. A `cargo` command names packages,
//! targets and features that `cargo metadata` lists, and a `cargo make` task
//! that `Makefile.toml` defines. A media relay command is left to the
//! `doc_commands` test of `iroh-live-relay`, which can name its arguments. A
//! command outside the [`UNCHECKED`] list fails, so a new kind is noticed.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use clap::Parser;
use serde::Deserialize;

use self::scan::{Program, ShellLine, program_args, shell_lines};
use crate::{Cli, Command, args::CaptureArgs, rendition};

mod scan;

/// Commands that are not checked: shell builtins and coreutils, downloads,
/// toolchains and package managers, moq-cli's `moq`, tools on a remote
/// machine, an Android device or a Raspberry Pi, and the binaries the docs
/// copy to a Pi.
const UNCHECKED: &str = "cd chmod export ls mv reboot usermod \
    apt curl git npm pacman rustup moq \
    $ADB raspi-config rpicam-hello scp ssh ./pi-zero-demo ./publish-pi";

/// The `cargo make` files whose tasks a `cargo make` command may name.
///
/// The docs run the Android tasks from `demos/android`, after a `cd`.
const MAKEFILES: &[&str] = &["Makefile.toml", "demos/android/Makefile.toml"];

/// The `cargo metadata` fields the cargo checks read.
#[derive(Debug, Deserialize)]
struct Metadata {
    packages: Vec<Package>,
}

/// A workspace package in [`Metadata`].
#[derive(Debug, Deserialize)]
struct Package {
    name: String,
    features: BTreeMap<String, Vec<String>>,
    targets: Vec<Target>,
}

impl Package {
    /// Returns the target of this kind and name.
    fn target(&self, kind: &str, name: &str) -> Option<&Target> {
        self.targets
            .iter()
            .find(|target| target.name == name && target.kind.iter().any(|k| k == kind))
    }
}

/// A target of a [`Package`]: a library, binary, example, test or bench.
#[derive(Debug, Deserialize)]
struct Target {
    name: String,
    kind: Vec<String>,
    #[serde(default, rename = "required-features")]
    required_features: Vec<String>,
}

/// What the checks compare a command against, loaded once.
#[derive(Debug)]
struct Context {
    root: PathBuf,
    packages: Vec<Package>,
    make_tasks: BTreeSet<String>,
    ticket: String,
    room: String,
    endpoint_id: String,
}

impl Context {
    /// Loads the workspace metadata, the `cargo make` tasks and the placeholder values.
    fn load() -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .canonicalize()
            .expect("the repository root");
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let output = std::process::Command::new(cargo)
            .args("metadata --no-deps --offline --format-version 1".split(' '))
            .current_dir(&root)
            .output()
            .expect("cargo metadata runs");
        assert!(output.status.success(), "cargo metadata failed");
        let metadata: Metadata =
            serde_json::from_slice(&output.stdout).expect("cargo metadata parses");
        let mut make_tasks = BTreeSet::new();
        for makefile in MAKEFILES {
            let text = std::fs::read_to_string(root.join(makefile)).expect("the makefile reads");
            let table: toml::Table = text.parse().expect("the makefile parses");
            if let Some(toml::Value::Table(tasks)) = table.get("tasks") {
                make_tasks.extend(tasks.keys().cloned());
            }
        }
        Self {
            root,
            packages: metadata.packages,
            make_tasks,
            ticket: iroh_live::layout::LiveLayout::default()
                .ticket(iroh::SecretKey::generate().public(), "hello")
                .expect("a valid ticket")
                .to_string(),
            room: iroh_live::rooms::RoomTicket::generate().to_string(),
            endpoint_id: iroh::SecretKey::generate().public().to_string(),
        }
    }

    /// Checks one command and returns the kind it counts as.
    fn check(&self, page: &ShellLine, words: &[String]) -> Result<&'static str, String> {
        if let Some((program, args)) = program_args(words) {
            if words[0] == "cargo" {
                self.check_cargo(&words[1..])?;
            }
            return match program {
                Program::Irl => self.check_irl(args).map(|()| "irl"),
                Program::Relay => Ok("iroh-live-relay (checked by its own test)"),
            };
        }
        let name = words[0].as_str();
        if UNCHECKED
            .split_whitespace()
            .any(|unchecked| unchecked == name)
        {
            return Ok("unchecked");
        }
        if name == "cargo" {
            return self.check_cargo(&words[1..]);
        }
        // A script must exist, beside the page or from the root. One that
        // forwards to cargo gets its package flags checked.
        if name.starts_with("./") {
            let dir = self.root.join(&page.file);
            let dir = dir.parent().expect("a page has a directory");
            if !dir.join(name).exists() && !self.root.join(name).exists() {
                return Err(format!("no script {name}"));
            }
            if words.iter().any(|word| word == "-p") {
                self.check_targets(&words[1..])?;
            }
            return Ok("script");
        }
        Err(format!(
            "`{name}` is unknown: check it in doc_commands.rs, or add it to UNCHECKED"
        ))
    }

    /// Checks the arguments of a `cargo` command.
    fn check_cargo(&self, args: &[String]) -> Result<&'static str, String> {
        let subcommand = args.first().map_or("", String::as_str);
        match subcommand {
            "make" => {
                let task = args.get(1).ok_or("cargo make names no task")?;
                if !self.make_tasks.contains(task) {
                    return Err(format!("no Makefile.toml has a task {task}"));
                }
                // The cross-build tasks forward what follows `--` to cargo.
                if let Some(split) = args.iter().position(|arg| arg == "--") {
                    self.check_targets(&args[split + 1..])?;
                }
                Ok("cargo make")
            }
            "build" | "check" | "clippy" | "doc" | "run" | "test" => {
                self.check_targets(&args[1..])?;
                Ok("cargo")
            }
            // A tool from crates.io, or a package of the workspace.
            "install" => match args.iter().position(|arg| arg == "--path") {
                Some(at) => {
                    let path = args.get(at + 1).ok_or("--path needs a value")?;
                    if self.root.join(path).join("Cargo.toml").exists() {
                        Ok("cargo")
                    } else {
                        Err(format!("no package at {path}"))
                    }
                }
                None => Ok("unchecked"),
            },
            _ => Err(format!(
                "cargo {subcommand} is unknown: check it in doc_commands.rs"
            )),
        }
    }

    /// Checks that the package, examples, binaries and features exist, and
    /// that the features cover the examples' and binaries' required ones.
    fn check_targets(&self, args: &[String]) -> Result<(), String> {
        let (mut name, mut features, mut targets) = (None, BTreeSet::new(), Vec::new());
        let (mut all_features, mut no_default) = (false, false);
        let mut args = args.iter().take_while(|arg| *arg != "--");
        while let Some(arg) = args.next() {
            let (flag, inline) = match arg.split_once('=') {
                Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_string())),
                _ => (arg.as_str(), None),
            };
            let mut value = || {
                inline
                    .clone()
                    .or_else(|| args.next().cloned())
                    .ok_or_else(|| format!("{flag} needs a value"))
            };
            match flag {
                "-p" | "--package" => name = Some(value()?),
                "-F" | "--features" => {
                    let list = value()?;
                    features.extend(
                        list.split([',', ' '])
                            .filter(|f| !f.is_empty())
                            .map(String::from),
                    );
                }
                "--example" => targets.push(("example", value()?)),
                "--bin" => targets.push(("bin", value()?)),
                "--all-features" => all_features = true,
                "--no-default-features" => no_default = true,
                _ => {}
            }
        }
        // Without `-p`, cargo looks for the targets in every package.
        let package = match &name {
            Some(name) => self.packages.iter().find(|p| p.name == *name),
            None if targets.is_empty() && features.is_empty() => return Ok(()),
            None if !features.is_empty() => return Err("names features without -p".into()),
            None => {
                let mut found = self.packages.iter().filter(|p| {
                    targets
                        .iter()
                        .all(|(kind, name)| p.target(kind, name).is_some())
                });
                found.next().filter(|_| found.next().is_none())
            }
        };
        let package = package.ok_or_else(|| match &name {
            Some(name) => format!("no package {name} in the workspace"),
            None => format!("no single package has {targets:?}"),
        })?;
        // `dep/feature` names a dependency's feature, which is not checked.
        if let Some(feature) = features
            .iter()
            .find(|f| !f.contains('/') && !package.features.contains_key(*f))
        {
            return Err(format!("{} has no feature {feature}", package.name));
        }
        let mut enabled: BTreeSet<&str> = if all_features {
            package.features.keys().map(String::as_str).collect()
        } else {
            features.iter().map(String::as_str).collect()
        };
        if !no_default {
            enabled.insert("default");
        }
        let mut stack: Vec<&str> = enabled.iter().copied().collect();
        while let Some(feature) = stack.pop() {
            for implied in package.features.get(feature).into_iter().flatten() {
                if package.features.contains_key(implied) && enabled.insert(implied) {
                    stack.push(implied);
                }
            }
        }
        for (kind, name) in &targets {
            let target = package
                .target(kind, name)
                .ok_or_else(|| format!("{} has no {kind} {name}", package.name))?;
            let missing: Vec<&str> = target
                .required_features
                .iter()
                .map(String::as_str)
                .filter(|feature| !enabled.contains(feature))
                .collect();
            if !missing.is_empty() {
                return Err(format!(
                    "{kind} {name} needs --features {}",
                    missing.join(",")
                ));
            }
        }
        Ok(())
    }

    /// Parses an `irl` command with its placeholders filled in.
    fn check_irl(&self, words: Vec<String>) -> Result<(), String> {
        // An unknown placeholder fails, so a new one is added here on purpose.
        let is_room = words.get(1).map(String::as_str) == Some("room");
        let words: Vec<String> = words
            .into_iter()
            .map(|word| match word.as_str() {
                "<TICKET>" if is_room => self.room.clone(),
                "<TICKET>" => self.ticket.clone(),
                "<RELAY_ENDPOINT_ID>" => self.endpoint_id.clone(),
                // A stored key's public key, as `irl key` prints it.
                key if key.starts_with('<') && key.ends_with("_KEY>") => self.endpoint_id.clone(),
                "<NAME>" => "720p".into(),
                _ => word.replace("<id>", "0"),
            })
            .collect();
        if let Some(word) = words.iter().find(|w| w.contains('<') && w.contains('>')) {
            return Err(format!("unknown placeholder {word}"));
        }
        match Cli::try_parse_from(&words) {
            Ok(cli) => check_capture(&cli).map_err(|err| err.to_string()),
            Err(err) => match err.kind() {
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion => {
                    Ok(())
                }
                _ => Err(err.to_string().lines().next().unwrap_or("").to_string()),
            },
        }
    }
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
fn every_command_in_the_docs_checks() {
    let context = Context::load();
    let (mut counts, mut failures) = (BTreeMap::<&str, usize>::new(), Vec::new());
    for page in shell_lines(&context.root) {
        let location = format!("{}:{}: `{}`", page.file.display(), page.line, page.text);
        let Some(commands) = &page.commands else {
            failures.push(format!("{location}\n    unbalanced quotes"));
            continue;
        };
        for words in commands {
            match context.check(&page, words) {
                Ok(kind) => *counts.entry(kind).or_default() += 1,
                Err(err) => failures.push(format!("{location}\n    {err}")),
            }
        }
    }
    assert!(
        counts.get("irl").is_some_and(|n| *n > 0),
        "found no `irl` commands"
    );
    assert!(
        failures.is_empty(),
        "{} commands in the docs fail their check:\n{}",
        failures.len(),
        failures.join("\n")
    );
    for (kind, count) in counts {
        println!("{count:4} {kind}");
    }
}

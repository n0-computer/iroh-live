//! Checks that the hand-written docs agree with their sources of truth.
//!
//! - Every moq version that a Markdown file names matches the one that the
//!   root `Cargo.toml` uses.
//! - Every Cargo feature of each crate that `docs/reference/features.md`
//!   links to in its crate table appears in it.
//!
//! The Rust samples compile as doctests of `doc-tests`, and the CLI flags
//! are checked by a unit test in `iroh-live-cli`, since clap is the source
//! of truth there.

use std::path::Path;

use anyhow::{Result, bail};
use fs_err as fs;
use regex::Regex;

use crate::markdown::markdown_files;

/// Runs the checks and fails if one finds a problem.
pub(crate) fn run(root: &Path) -> Result<()> {
    let mut errors = check_moq_version(root)?;
    errors.extend(check_features(root)?);
    for error in &errors {
        println!("{error}");
    }
    println!("check-docs: {} problems", errors.len());
    if !errors.is_empty() {
        bail!("{} docs problems", errors.len());
    }
    Ok(())
}

/// Returns a problem for every moq version in the Markdown that differs from the root's.
///
/// A moq crate line in a sample names the same `major.minor` as `moq-net` in the
/// root `Cargo.toml`, and no sample builds moq from git.
fn check_moq_version(root: &Path) -> Result<Vec<String>> {
    let manifest: toml::Table = fs::read_to_string(root.join("Cargo.toml"))?.parse()?;
    let moq_net = &manifest["workspace"]["dependencies"]["moq-net"];
    let Some(version) = moq_net
        .as_str()
        .or_else(|| moq_net.get("version").and_then(|v| v.as_str()))
    else {
        return Ok(vec![
            "the root Cargo.toml must take moq-net from crates.io by version".to_string(),
        ]);
    };
    let minor = version.splitn(3, '.').take(2).collect::<Vec<_>>().join(".");
    let moq_dep = Regex::new(
        r#"(?m)^(?:moq-[a-z]+|hang)\s*=\s*(?:"([0-9.]+)"|\{[^\n]*?version\s*=\s*"([0-9.]+)")"#,
    )
    .unwrap();
    let moq_git = Regex::new(r#"github\.com/moq-dev/moq"[^\n]*?rev\s*="#).unwrap();
    let mut errors = Vec::new();
    for md in markdown_files(root)? {
        let text = fs::read_to_string(&md)?;
        let rel = md.strip_prefix(root)?.display();
        for caps in moq_dep.captures_iter(&text) {
            let named = caps.get(1).or_else(|| caps.get(2)).unwrap().as_str();
            if named != minor && !named.starts_with(&format!("{minor}.")) {
                errors.push(format!(
                    "{rel} names moq version {named}, but Cargo.toml uses {version}"
                ));
            }
        }
        if moq_git.is_match(&text) {
            errors.push(format!(
                "{rel} builds moq from git, but Cargo.toml uses {version} from crates.io"
            ));
        }
    }
    Ok(errors)
}

/// Returns a problem for every Cargo feature missing from the feature reference.
///
/// The crates are the ones the reference's crate table links to.
fn check_features(root: &Path) -> Result<Vec<String>> {
    let doc = fs::read_to_string(root.join("docs/reference/features.md"))?;
    let link = Regex::new(r"\]\(\.\./\.\./([a-z0-9-]+)\)").unwrap();
    let mut errors = Vec::new();
    for krate in link.captures_iter(&doc).map(|c| c[1].to_string()) {
        let manifest: toml::Table =
            fs::read_to_string(root.join(&krate).join("Cargo.toml"))?.parse()?;
        let features = manifest.get("features").and_then(|f| f.as_table());
        for feature in features.into_iter().flat_map(|f| f.keys()) {
            if feature != "default" && !doc.contains(&format!("`{feature}`")) {
                errors.push(format!(
                    "feature `{feature}` of {krate} is missing from docs/reference/features.md"
                ));
            }
        }
    }
    Ok(errors)
}

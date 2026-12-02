//! Checks that the hand-written docs agree with their sources of truth.
//!
//! - Every moq git rev that a Markdown file names equals the one that the root
//!   `Cargo.toml` pins.
//! - Every Cargo feature of `iroh-live` and `iroh-live-cli` appears in
//!   `docs/reference/features.md`.
//!
//! The Rust samples compile as doctests of `doc-tests`, and the CLI flags
//! are checked by a unit test in `iroh-live-cli`, since clap is the source
//! of truth there.

use std::{collections::BTreeSet, path::Path};

use anyhow::{Result, bail};
use fs_err as fs;
use regex::Regex;

use crate::markdown::markdown_files;

/// Runs the checks and fails if one finds a problem.
pub(crate) fn run(root: &Path) -> Result<()> {
    let mut errors = check_moq_rev(root)?;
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

/// Returns a problem for every moq rev in the Markdown that differs from the pinned one.
fn check_moq_rev(root: &Path) -> Result<Vec<String>> {
    let moq_rev = Regex::new(r#"github\.com/moq-dev/moq"[^\n]*?rev\s*=\s*"([0-9a-f]+)""#).unwrap();
    let pinned_rev = Regex::new(r"pinned to rev `([0-9a-f]+)`").unwrap();
    let manifest = fs::read_to_string(root.join("Cargo.toml"))?;
    let pinned: BTreeSet<&str> = moq_rev
        .captures_iter(&manifest)
        .map(|c| c.get(1).unwrap().as_str())
        .collect();
    let [rev] = pinned.into_iter().collect::<Vec<_>>()[..] else {
        return Ok(vec![
            "the root Cargo.toml must pin exactly one moq rev".to_string(),
        ]);
    };
    let mut errors = Vec::new();
    for md in markdown_files(root)? {
        let text = fs::read_to_string(&md)?;
        for caps in moq_rev
            .captures_iter(&text)
            .chain(pinned_rev.captures_iter(&text))
        {
            if &caps[1] != rev {
                let rel = md.strip_prefix(root)?.display();
                errors.push(format!(
                    "{rel} names moq rev {}, but Cargo.toml pins {rev}",
                    &caps[1]
                ));
            }
        }
    }
    Ok(errors)
}

/// Returns a problem for every Cargo feature missing from the feature reference.
fn check_features(root: &Path) -> Result<Vec<String>> {
    let doc = fs::read_to_string(root.join("docs/reference/features.md"))?;
    let mut errors = Vec::new();
    for krate in ["iroh-live", "iroh-live-cli"] {
        let manifest: toml::Table =
            fs::read_to_string(root.join(krate).join("Cargo.toml"))?.parse()?;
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

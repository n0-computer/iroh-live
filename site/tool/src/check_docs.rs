//! Checks that the hand-written docs agree with their sources of truth.
//!
//! - Every moq version that a Markdown file names matches the one that the
//!   root `Cargo.toml` uses.
//! - Every Cargo feature of each crate that `docs/reference/features.md`
//!   links to has a table row there, in that crate's part of the page.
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
/// The root `Cargo.toml` takes `moq-net` either from crates.io by version or
/// from git at a rev. A moq crate line in a sample names the same `major.minor`
/// in the first case and the same rev in the second, and never the other source.
fn check_moq_version(root: &Path) -> Result<Vec<String>> {
    let manifest: toml::Table = fs::read_to_string(root.join("Cargo.toml"))?.parse()?;
    let moq_net = &manifest["workspace"]["dependencies"]["moq-net"];
    let version = moq_net
        .as_str()
        .or_else(|| moq_net.get("version").and_then(|v| v.as_str()));
    let rev = moq_net.get("rev").and_then(|v| v.as_str());
    let source = match (version, rev) {
        (_, Some(rev)) => format!("moq from git at {rev}"),
        (Some(version), None) => format!("moq {version} from crates.io"),
        (None, None) => {
            return Ok(vec![
                "the root Cargo.toml must take moq-net by version or by git rev".to_string(),
            ]);
        }
    };
    let minor = version.map(|v| v.splitn(3, '.').take(2).collect::<Vec<_>>().join("."));
    let moq_dep = Regex::new(
        r#"(?m)^(?:moq-[a-z]+|hang)\s*=\s*(?:"([0-9.]+)"|\{[^\n]*?version\s*=\s*"([0-9.]+)")"#,
    )
    .unwrap();
    let moq_git = Regex::new(r#"github\.com/moq-dev/moq"[^\n]*?rev\s*=\s*"([0-9a-f]+)""#).unwrap();
    let mut errors = Vec::new();
    for md in markdown_files(root)? {
        let text = fs::read_to_string(&md)?;
        let rel = md.strip_prefix(root)?.display();
        for caps in moq_dep.captures_iter(&text) {
            let named = caps.get(1).or_else(|| caps.get(2)).unwrap().as_str();
            let same = rev.is_none()
                && minor
                    .as_deref()
                    .is_some_and(|m| named == m || named.starts_with(&format!("{m}.")));
            if !same {
                errors.push(format!(
                    "{rel} names moq version {named}, but Cargo.toml uses {source}"
                ));
            }
        }
        for caps in moq_git.captures_iter(&text) {
            let named = &caps[1];
            if rev != Some(named) {
                errors.push(format!(
                    "{rel} builds moq from git at {named}, but Cargo.toml uses {source}"
                ));
            }
        }
    }
    Ok(errors)
}

/// Returns a problem for every Cargo feature that the feature reference does
/// not list for its crate.
///
/// The crates are the ones the reference links to as `../../<crate>`. Finding
/// none is a problem too, since the check would pass without looking at a
/// feature.
fn check_features(root: &Path) -> Result<Vec<String>> {
    let doc = fs::read_to_string(root.join("docs/reference/features.md"))?;
    let link = Regex::new(r"\]\(\.\./\.\./([a-z0-9-]+)\)").unwrap();
    let mut errors = Vec::new();
    let mut crates = 0;
    for krate in link.captures_iter(&doc).map(|c| c[1].to_string()) {
        crates += 1;
        let manifest: toml::Table =
            fs::read_to_string(root.join(&krate).join("Cargo.toml"))?.parse()?;
        let features = manifest.get("features").and_then(|f| f.as_table());
        for feature in features.into_iter().flat_map(|f| f.keys()) {
            if feature != "default" && !lists_feature(&doc, &krate, feature) {
                errors.push(format!(
                    "feature `{feature}` of {krate} has no table row for {krate} in docs/reference/features.md"
                ));
            }
        }
    }
    if crates == 0 {
        errors.push(
            "docs/reference/features.md links to no crate, so no feature was checked".to_string(),
        );
    }
    Ok(errors)
}

/// Returns whether a table row of `doc` lists `feature` for `krate`.
///
/// Such a row names the feature in its first cell and sits in the section
/// whose heading is the crate's name, or it names the crate in its first cell
/// and the feature in a later one, as in the table of the lower crates. A
/// mention in the text, or in another crate's part, does not count.
fn lists_feature(doc: &str, krate: &str, feature: &str) -> bool {
    let (krate_cell, feature) = (format!("`{krate}`"), format!("`{feature}`"));
    let mut section = "";
    doc.lines().any(|line| {
        if line.starts_with('#') {
            section = line.trim_start_matches('#').trim();
        }
        let Some((first, rest)) = line.strip_prefix('|').and_then(|row| row.split_once('|')) else {
            return false;
        };
        (section == krate && first.contains(&feature))
            || (first.trim() == krate_cell && rest.contains(&feature))
    })
}

#[cfg(test)]
mod tests {
    use super::lists_feature;

    #[test]
    fn a_feature_counts_only_in_a_table_row_of_its_crate() {
        let doc = "| `stray` | a row above every heading |\n\
                   # Features\n\
                   ### facade\n\
                   `prose` is on by default.\n\
                   | `one`, `two` | implies `implied` |\n\
                   ### Other\n\
                   | `late` | a row of another section |\n\
                   | `lower` | `three` | `three` |\n\
                   | `other` | `four` | none |\n";
        for listed in ["one", "two"] {
            assert!(lists_feature(doc, "facade", listed), "{listed}");
        }
        for unlisted in ["stray", "prose", "implied", "late", "three", "four"] {
            assert!(!lists_feature(doc, "facade", unlisted), "{unlisted}");
        }
        assert!(lists_feature(doc, "lower", "three"));
        assert!(!lists_feature(doc, "lower", "four"));
    }
}

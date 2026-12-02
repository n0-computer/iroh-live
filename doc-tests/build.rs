//! Writes one doc item per Markdown page in `docs/` and per crate README.

use std::{fmt::Write, path::Path};

/// Collects the `.md` files under `dir`, recursively.
fn markdown(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("the directory reads") {
        let path = entry.expect("a directory entry").path();
        if path.is_dir() {
            markdown(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "md") {
            out.push(path);
        }
    }
}

/// Finds the pages and writes `pages.rs` with one doc item per page.
fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the crate sits in the workspace");
    let mut pages = vec![root.join("README.md")];
    markdown(&root.join("docs"), &mut pages);
    for entry in std::fs::read_dir(root).expect("the workspace reads") {
        let readme = entry.expect("a directory entry").path().join("README.md");
        if readme.is_file() {
            pages.push(readme);
        }
    }
    pages.sort();
    // A new or moved page changes `docs/`, and a new crate changes the manifest.
    println!("cargo:rerun-if-changed={}", root.join("docs").display());
    println!(
        "cargo:rerun-if-changed={}",
        root.join("Cargo.toml").display()
    );
    let mut items = String::new();
    for page in &pages {
        println!("cargo:rerun-if-changed={}", page.display());
        let rel = page
            .strip_prefix(root)
            .expect("a page under the root")
            .to_string_lossy();
        let name: String = rel
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        writeln!(
            items,
            "#[doc = include_str!({:?})]\npub struct {name};",
            page.display().to_string()
        )
        .expect("writing to a String succeeds");
    }
    let out = std::env::var("OUT_DIR").expect("cargo sets OUT_DIR");
    std::fs::write(Path::new(&out).join("pages.rs"), items).expect("pages.rs writes");
}

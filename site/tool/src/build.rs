//! `site build`: mdBook, the front page, the API docs and the post-build step.

use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};
use fs_err as fs;

use crate::{
    html, layout, markdown,
    seo::{self, Site},
};

/// The git dependencies that the public API names. rustdoc links to them
/// only if their docs are built into the same directory.
const GIT_DEPS: &[&str] = &[
    "moq-net",
    "hang",
    "moq-mux",
    "moq-json",
    "moq-audio",
    "moq-video",
];

/// Builds the site into `site/build` and returns that directory.
///
/// `base` is the URL path the site is served under, with a leading and a
/// trailing slash. Only the 404 pages use absolute URLs, every other link is
/// relative.
pub(crate) fn run(root: &Path, site: &Site, base: &str) -> Result<PathBuf> {
    let src = root.join("site");
    let out = src.join("build");
    if out.exists() {
        fs::remove_dir_all(&out)?;
    }
    let exe = env::current_exe()?;
    let status = Command::new("mdbook")
        .arg("build")
        .arg(&src)
        .env("MDBOOK_OUTPUT__HTML__SITE_URL", format!("{base}docs/"))
        // For the preprocessor, which makes links to the site relative.
        .env("SITE_URL", &site.url)
        // The installed binary, in place of the `cargo run` that book.toml names.
        .env(
            "MDBOOK_PREPROCESSOR__REPO_LINKS__COMMAND",
            format!("'{}' preprocess", exe.display()),
        )
        .status()
        .context("running mdbook; site/README.md names the version to install")?;
    ensure!(status.success(), "mdbook build failed");

    // The front page, with the shared header and the Rust programs of the
    // library quickstart filled in.
    let landing = fs::read_to_string(src.join("landing/index.html"))?;
    let landing = layout::outside_page(&src, &landing, "docs/").context("landing/index.html")?;
    fs::write(
        out.join("index.html"),
        markdown::fill_snippets(&landing, &root.join("docs"))?,
    )?;
    copy_dir(&src.join("landing/assets"), &out.join("assets"))?;
    fs::copy(
        src.join("theme/favicon.svg"),
        out.join("assets/favicon.svg"),
    )?;
    fs::copy(src.join("theme/site.css"), out.join("assets/site.css"))?;
    fs::copy(src.join("theme/og-image.png"), out.join(seo::IMAGE))?;
    if site.api {
        let libraries = api_docs(root, &out.join("api"))?;
        let index = fs::read_to_string(src.join("api-index.html"))?;
        let index = layout::outside_page(&src, &index, "../docs/")
            .and_then(|index| {
                layout::fill_marker(&index, "<!-- api-crates -->", &cards(&libraries))
            })
            .context("api-index.html")?;
        fs::write(out.join("api/index.html"), index)?;
    }
    html::post_build(&out, &layout::summary(&root.join("docs"))?, site)?;
    // Vercel serves the root 404.html for every missing path. mdBook's copy
    // sets `<base>` to the docs, so its links work from any URL.
    fs::copy(out.join("docs/404.html"), out.join("404.html"))?;
    fs::copy(src.join("vercel.json"), out.join("vercel.json"))?;
    println!("site written to {} (base path {base})", out.display());
    html::check(&out)?;
    Ok(out)
}

/// A library crate of the workspace, which the API docs cover.
#[derive(Debug)]
struct Library {
    /// The package name, such as `iroh-live`.
    name: String,
    /// The `description` of its `Cargo.toml`.
    description: String,
}

/// The facade, whose card spans the API index.
const FACADE: &str = "iroh-live";

/// Returns the cards of the API index: the facade first, then the other
/// libraries in workspace order.
fn cards(libraries: &[Library]) -> String {
    let (facade, rest): (Vec<_>, Vec<_>) = libraries.iter().partition(|l| l.name == FACADE);
    facade
        .into_iter()
        .chain(rest)
        .map(|library| {
            let dir = library.name.replace('-', "_");
            let class = if library.name == FACADE {
                r#" class="primary""#
            } else {
                ""
            };
            format!(
                "    <li><a{class} href=\"{dir}/index.html\"><strong>{dir}</strong><span>{}</span></a></li>\n",
                layout::escape(&library.description)
            )
        })
        .collect()
}

/// Runs `cargo doc` over the library crates and the git dependencies they
/// expose, copies the output to `dest`, and returns the library crates.
///
/// The library crates are the workspace members that are published, which
/// leaves out the CLI, the demos and the tools. `-Zrustdoc-map` links types
/// from crates.io dependencies to docs.rs. It is unstable, so
/// `RUSTC_BOOTSTRAP=1` enables it on stable for this one command.
fn api_docs(root: &Path, dest: &Path) -> Result<Vec<Library>> {
    let output = Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--no-deps", "--locked"])
        .current_dir(root)
        .output()?;
    ensure!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let meta: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let target = PathBuf::from(
        meta["target_directory"]
            .as_str()
            .context("no target_directory")?,
    );
    let libraries: Vec<Library> = meta["packages"]
        .as_array()
        .context("no packages")?
        .iter()
        .filter(|p| {
            let lib = p["targets"].as_array().into_iter().flatten().any(|t| {
                t["kind"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|k| k == "lib")
            });
            // `publish = false` shows as an empty registry list.
            let published = p["publish"].as_array().is_none_or(|r| !r.is_empty());
            lib && published
        })
        .map(|p| {
            let name = p["name"].as_str().context("a package without a name")?;
            let description = p["description"]
                .as_str()
                .with_context(|| format!("{name} has no description in its Cargo.toml"))?;
            Ok(Library {
                name: name.to_string(),
                description: description.to_string(),
            })
        })
        .collect::<Result<_>>()?;
    let members: Vec<&str> = libraries.iter().map(|l| l.name.as_str()).collect();
    // rustdoc links to a sibling crate's docs only if its directory exists
    // when rustdoc starts, and cargo removes a crate's directory before it
    // documents the crate again. So the git dependencies get their own first
    // run (cargo takes no `--all-features` for them), and the members follow.
    cargo_doc(root, GIT_DEPS, false)?;
    cargo_doc(root, &members, true)?;
    copy_dir(&target.join("doc"), dest)?;
    Ok(libraries)
}

/// Runs `cargo doc` with docs.rs links over `packages`.
fn cargo_doc(root: &Path, packages: &[&str], all_features: bool) -> Result<()> {
    // SITE_CARGO replaces `cargo`, for a wrapper that limits concurrent builds.
    let cargo = env::var("SITE_CARGO").unwrap_or_else(|_| "cargo".to_string());
    let mut cargo = cargo.split_whitespace();
    let mut cmd = Command::new(cargo.next().context("SITE_CARGO is empty")?);
    cmd.args(cargo)
        .current_dir(root)
        .env("RUSTC_BOOTSTRAP", "1")
        .args(["doc", "--locked", "--no-deps", "-Zrustdoc-map"])
        .args([
            "--config",
            r#"doc.extern-map.registries.crates-io="https://docs.rs/""#,
        ]);
    if all_features {
        cmd.arg("--all-features");
    }
    for p in packages {
        cmd.args(["-p", p]);
    }
    println!("documenting {}", packages.join(" "));
    ensure!(cmd.status()?.success(), "cargo doc failed");
    Ok(())
}

/// Copies the directory `from` and its contents to `to`.
fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    for entry in walkdir::WalkDir::new(from) {
        let entry = entry?;
        let dest = to.join(entry.path().strip_prefix(from)?);
        if entry.file_type().is_dir() {
            fs::create_dir_all(&dest)?;
        } else {
            fs::copy(entry.path(), &dest)?;
        }
    }
    Ok(())
}

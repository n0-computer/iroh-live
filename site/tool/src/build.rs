//! `site build`: mdBook, the front page, the API docs and the post-build step.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};

use crate::{
    html, layout, markdown,
    seo::{self, Site},
};

/// Workspace members that are not libraries a reader codes against.
const NOT_API: &[&str] = &[
    "iroh-live-cli",
    "iroh-live-android",
    "gles-yuv",
    "pi-zero-demo",
    "iroh-live-site",
    "iroh-live-doc-tests",
];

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
        // The installed binary, in place of the `cargo run` that book.toml names.
        .env(
            "MDBOOK_PREPROCESSOR__REPO_LINKS__COMMAND",
            format!("'{}' preprocess", exe.display()),
        )
        .status()
        .context("running mdbook; install it with `cargo install --locked mdbook@0.5.2`")?;
    ensure!(status.success(), "mdbook build failed");

    // The front page, with the shared header and the Rust programs of the
    // library quickstart filled in.
    let landing = fs::read_to_string(src.join("landing/index.html"))?;
    let landing = layout::insert_header(&landing, &layout::header(&src, "docs/")?)
        .context("landing/index.html")?;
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
        api_docs(root, &out.join("api"))?;
        let index = fs::read_to_string(src.join("api-index.html"))?;
        let index = layout::insert_header(&index, &layout::header(&src, "../docs/")?)
            .context("api-index.html")?;
        fs::write(out.join("api/index.html"), index)?;
    }
    html::post_build(&out, &layout::summary(&root.join("docs"))?, site)?;
    // GitHub Pages serves the root 404.html for every missing path. mdBook's
    // copy sets `<base>` to the docs, so its links work from any URL.
    fs::copy(out.join("docs/404.html"), out.join("404.html"))?;
    // GitHub Pages would otherwise run Jekyll over the output.
    fs::write(out.join(".nojekyll"), "")?;
    fs::copy(src.join("vercel.json"), out.join("vercel.json"))?;
    println!("site written to {} (base path {base})", out.display());
    html::check(&out)?;
    Ok(out)
}

/// Runs `cargo doc` over the library crates and the git dependencies they
/// expose, and copies the output to `dest`.
///
/// `-Zrustdoc-map` links types from crates.io dependencies to docs.rs. It is
/// unstable, so `RUSTC_BOOTSTRAP=1` enables it on stable for this one command.
/// See `plans/site/7-api-docs-links.md`.
fn api_docs(root: &Path, dest: &Path) -> Result<()> {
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
    let members: Vec<&str> = meta["packages"]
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
            lib && !NOT_API.contains(&p["name"].as_str().unwrap_or_default())
        })
        .filter_map(|p| p["name"].as_str())
        .collect();
    // rustdoc links to a sibling crate's docs only if its directory exists
    // when rustdoc starts, and cargo removes a crate's directory before it
    // documents the crate again. So the git dependencies get their own first
    // run (cargo takes no `--all-features` for them), and the members follow.
    cargo_doc(root, GIT_DEPS, false)?;
    cargo_doc(root, &members, true)?;
    copy_dir(&target.join("doc"), dest)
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

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    for entry in walkdir::WalkDir::new(from) {
        let entry = entry?;
        let dest = to.join(entry.path().strip_prefix(from)?);
        if entry.file_type().is_dir() {
            fs::create_dir_all(&dest)?;
        } else {
            fs::copy(entry.path(), &dest)
                .with_context(|| format!("copying {}", entry.path().display()))?;
        }
    }
    Ok(())
}

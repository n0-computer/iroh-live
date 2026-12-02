//! Builds, checks and serves the iroh-live site.
//!
//! `site/README.md` describes the commands. Run them with
//! `cargo run -p iroh-live-site -- <command>`, or through the `site*` tasks in
//! `Makefile.toml`.

use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::{Parser, Subcommand};

mod build;
mod check_docs;
mod html;
mod layout;
mod markdown;
mod seo;
mod serve;

#[derive(Debug, Parser)]
#[command(name = "site", about = "Builds, checks and serves the iroh-live site")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Builds the site into site/build and checks its links.
    Build {
        /// Skips the API docs, which need the system libraries of a full build.
        #[arg(long)]
        no_api: bool,
        /// Sets the URL path that the site is served under, such as `/docs-test/`.
        #[arg(long, env = "SITE_BASE", default_value = "/")]
        base: String,
        /// Sets the production root URL, for canonical links, the sitemap and
        /// the API links of a build without API docs.
        #[arg(long, env = "SITE_URL", default_value = seo::DEFAULT_URL)]
        site_url: String,
        /// Marks the build as a preview: every page gets `noindex` and
        /// `robots.txt` disallows all.
        #[arg(long, env = "SITE_PREVIEW", value_parser = clap::builder::BoolishValueParser::new())]
        preview: bool,
        /// Serves the site after the build, on PORT (default 3000).
        #[arg(long, value_name = "PORT", num_args = 0..=1, default_missing_value = "3000")]
        serve: Option<u16>,
    },
    /// Serves a built site on 127.0.0.1, with extensionless URLs resolved to `.html`.
    Serve {
        #[arg(long, short, default_value_t = 3000)]
        port: u16,
        /// Sets the URL path that the site is served under.
        #[arg(long, env = "SITE_BASE", default_value = "/")]
        base: String,
        /// Sets the directory to serve (default: site/build).
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Runs `check-md` and `check-docs` over the repository.
    Check,
    /// Checks the relative links and anchors in every Markdown file.
    CheckMd { root: Option<PathBuf> },
    /// Checks that the docs name the pinned moq rev and every Cargo feature.
    CheckDocs { root: Option<PathBuf> },
    /// Checks the links, anchors and visible text of a built site.
    CheckHtml { dir: Option<PathBuf> },
    /// Runs as the mdBook preprocessor that `site/book.toml` names.
    Preprocess {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, hide = true)]
        args: Vec<String>,
    },
    /// Prints a page with its `<!-- snippet: PAGE N -->` markers filled in.
    Snippets { page: PathBuf },
}

fn main() -> Result<()> {
    let root = repo();
    match Cli::parse().command {
        Command::Build {
            no_api,
            base,
            site_url,
            preview,
            serve,
        } => {
            let base = normalize_base(&base);
            let site = seo::Site::new(&site_url, preview, !no_api);
            let out = build::run(&root, &site, &base)?;
            if let Some(port) = serve {
                serve::run(&out, port, &base)?;
            }
        }
        Command::Serve { port, base, dir } => {
            let dir = dir.unwrap_or_else(|| root.join("site/build"));
            serve::run(&dir, port, &normalize_base(&base))?;
        }
        Command::Check => {
            let md = markdown::check_md(&root);
            let docs = check_docs::run(&root);
            md?;
            docs?;
        }
        Command::CheckMd { root: dir } => markdown::check_md(&dir.unwrap_or(root))?,
        Command::CheckDocs { root: dir } => check_docs::run(&dir.unwrap_or(root))?,
        Command::CheckHtml { dir } => html::check(&dir.unwrap_or_else(|| root.join("site/build")))?,
        Command::Preprocess { args } => {
            // mdBook asks `preprocess supports <renderer>` first. This one supports all.
            if args.first().map(String::as_str) != Some("supports") {
                markdown::preprocess()?;
            }
        }
        Command::Snippets { page } => {
            let text = std::fs::read_to_string(&page)?;
            print!("{}", markdown::fill_snippets(&text, &root.join("docs"))?);
        }
    }
    Ok(())
}

/// Returns the repository root, two levels above this crate.
fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repository root exists")
}

/// Returns `base` with exactly one leading and one trailing slash.
fn normalize_base(base: &str) -> String {
    let trimmed = base.trim_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        format!("/{trimmed}/")
    }
}

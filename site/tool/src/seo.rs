//! Per-page metadata for search engines and link previews, the sitemap and
//! `robots.txt`.
//!
//! Every page gets a canonical URL on the production site, a description,
//! and Open Graph and Twitter tags. A docs page's description is its
//! `<!-- description: ... -->` comment if it has one, or else its first
//! paragraph. A build served under another path than production, such as a
//! pull request preview, is marked `noindex`.

use std::{fmt::Write as _, fs, path::Path};

use anyhow::Result;
use regex::Regex;

/// Where the site is published, and what this build is.
#[derive(Debug, Clone)]
pub(crate) struct Site {
    /// The production root URL, with a trailing slash, such as `https://iroh.live/`.
    pub(crate) url: String,
    /// True if this build must not be indexed, such as a preview.
    pub(crate) noindex: bool,
    /// True if this build has the API docs under `api/`.
    pub(crate) api: bool,
}

impl Site {
    /// Returns the site for `url` (SITE_URL), served under the path `base`.
    ///
    /// A build is a preview, and gets `noindex`, if `base` differs from the
    /// path of `url`.
    pub(crate) fn new(url: &str, base: &str, api: bool) -> Self {
        let url = format!("{}/", url.trim_end_matches('/'));
        let path = url.splitn(4, '/').nth(3).unwrap_or_default();
        let noindex = format!("/{path}") != base;
        Self { url, noindex, api }
    }
}

/// The image for link previews, copied to `assets/` by `site build`.
pub(crate) const IMAGE: &str = "assets/og-image.png";

/// Returns the clean path of the page at `rel`, relative to the site root:
/// `docs/guides/publish.html` is `docs/guides/publish`, `index.html` is ``.
pub(crate) fn clean_path(rel: &str) -> String {
    let rel = rel.strip_suffix(".html").unwrap_or(rel);
    match rel.strip_suffix("index") {
        Some(dir) if dir.is_empty() || dir.ends_with('/') => dir.to_string(),
        _ => rel.to_string(),
    }
}

fn attr(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Returns plain text from an HTML fragment, with entities left as text.
fn plain(html: &str) -> String {
    let tags = Regex::new(r"<[^>]*>").unwrap();
    let text = tags.replace_all(html, "");
    let text = text
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'");
    let text = text.replace("&amp;", "&");
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Shortens `text` to about 160 characters, at a word boundary.
fn shorten(text: &str) -> String {
    const MAX: usize = 160;
    if text.chars().count() <= MAX {
        return text.to_string();
    }
    let mut out = String::new();
    for word in text.split(' ') {
        if out.chars().count() + word.chars().count() + 1 > MAX - 1 {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    format!("{}…", out.trim_end_matches([',', ';', ':', '.']))
}

/// Returns the description of a page: its `<!-- description: ... -->`
/// comment, its first paragraph after the title, or its existing meta
/// description, in that order.
fn description(page: &str, docs: bool) -> Option<String> {
    let comment = Regex::new(r"(?s)<!--\s*description:\s*(.*?)\s*-->").unwrap();
    if let Some(c) = comment.captures(page) {
        return Some(plain(&c[1]));
    }
    if docs {
        let first = Regex::new(r"(?s)</h1>\s*<p>(.*?)</p>").unwrap();
        if let Some(c) = first.captures(page) {
            return Some(shorten(&plain(&c[1])));
        }
    }
    let meta = Regex::new(r#"<meta name="description" content="([^"]*)">"#).unwrap();
    meta.captures(page).map(|c| plain(&c[1]))
}

/// Adds the canonical link, the description and the preview tags to the page
/// at `rel`, whose canonical page is `canonical` (a clean path).
pub(crate) fn head(page: &str, rel: &str, canonical: &str, site: &Site) -> String {
    let docs = rel.starts_with("docs/");
    let robots = if site.noindex {
        "\n<meta name=\"robots\" content=\"noindex\">"
    } else {
        ""
    };
    let name = rel.rsplit('/').next().unwrap_or_default();
    if matches!(name, "404.html" | "toc.html" | "print.html") {
        let tag = "\n<meta name=\"robots\" content=\"noindex\">";
        return page.replacen("</head>", &format!("{tag}\n</head>"), 1);
    }
    let title = Regex::new(r"(?s)<title>(.*?)</title>").unwrap();
    let title = title
        .captures(page)
        .map(|c| plain(&c[1]))
        .unwrap_or_default();
    let description = description(page, docs).unwrap_or_default();
    let url = format!("{}{canonical}", site.url);
    let image = format!("{}{IMAGE}", site.url);
    let (title, description) = (attr(&title), attr(&description));
    let mut tags = String::new();
    let _ = write!(
        tags,
        "<link rel=\"canonical\" href=\"{url}\">{robots}\n\
         <meta property=\"og:type\" content=\"website\">\n\
         <meta property=\"og:site_name\" content=\"iroh.live\">\n\
         <meta property=\"og:title\" content=\"{title}\">\n\
         <meta property=\"og:description\" content=\"{description}\">\n\
         <meta property=\"og:url\" content=\"{url}\">\n\
         <meta property=\"og:image\" content=\"{image}\">\n\
         <meta name=\"twitter:card\" content=\"summary_large_image\">\n\
         <meta name=\"twitter:title\" content=\"{title}\">\n\
         <meta name=\"twitter:description\" content=\"{description}\">\n\
         <meta name=\"twitter:image\" content=\"{image}\">\n"
    );
    let meta = Regex::new(r#"<meta name="description" content="[^"]*">"#).unwrap();
    let tag = format!("<meta name=\"description\" content=\"{description}\">");
    let page = if meta.is_match(page) {
        meta.replace(page, regex::NoExpand(&tag)).into_owned()
    } else {
        tags.insert_str(0, &format!("{tag}\n"));
        page.to_string()
    };
    page.replacen("</head>", &format!("{tags}</head>"), 1)
}

/// Writes `sitemap.xml` with the front page and the docs pages, and
/// `robots.txt`, which points at it or, for a preview, disallows all.
pub(crate) fn sitemap(out: &Path, pages: &[String], site: &Site) -> Result<()> {
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n",
    );
    for page in pages {
        let _ = writeln!(xml, "  <url><loc>{}{page}</loc></url>", site.url);
    }
    xml.push_str("</urlset>\n");
    fs::write(out.join("sitemap.xml"), xml)?;
    let robots = if site.noindex {
        "User-agent: *\nDisallow: /\n".to_string()
    } else {
        format!(
            "User-agent: *\nAllow: /\n\nSitemap: {}sitemap.xml\n",
            site.url
        )
    };
    fs::write(out.join("robots.txt"), robots)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_are_noindex() {
        assert!(!Site::new("https://iroh.live", "/", true).noindex);
        assert!(Site::new("https://iroh.live", "/preview/pr42/", true).noindex);
        let pages = Site::new(
            "https://n0-computer.github.io/iroh-live/",
            "/iroh-live/",
            true,
        );
        assert!(!pages.noindex);
        assert_eq!(pages.url, "https://n0-computer.github.io/iroh-live/");
    }

    #[test]
    fn describes_by_comment_or_first_paragraph() {
        let page = "<h1>T</h1>\n<p>First <code>a</code> &amp; b.</p><p>Second.</p>";
        assert_eq!(description(page, true).as_deref(), Some("First a & b."));
        let page = "<!-- description: Set by hand. --><h1>T</h1><p>First.</p>";
        assert_eq!(description(page, true).as_deref(), Some("Set by hand."));
        assert_eq!(clean_path("docs/index.html"), "docs/");
        assert_eq!(
            clean_path("docs/guides/publish.html"),
            "docs/guides/publish"
        );
    }
}

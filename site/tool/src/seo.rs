//! Per-page metadata for search engines and link previews, the sitemap and
//! `robots.txt`.
//!
//! Every page gets a canonical URL on the production site, a description,
//! and Open Graph and Twitter tags. A docs page's description is its
//! `<!-- description: ... -->` comment if it has one, or else its first
//! paragraph. A preview build, such as one for a pull request, is marked
//! `noindex`.

use std::{fmt::Write as _, path::Path};

use anyhow::Result;
use fs_err as fs;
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
    /// Returns the site for the production root `url`.
    ///
    /// A `preview` build gets `noindex` and a `robots.txt` that disallows all.
    pub(crate) fn new(url: &str, preview: bool, api: bool) -> Self {
        let url = format!("{}/", url.trim_end_matches('/'));
        Self {
            url,
            noindex: preview,
            api,
        }
    }
}

/// The production root URL, the default of `SITE_URL`.
pub(crate) const DEFAULT_URL: &str = "https://iroh.live/";

/// The image for link previews, copied to `assets/` by `site build`.
pub(crate) const IMAGE: &str = "assets/og-image.png";

/// Returns true for mdBook's 404 page and its no-script sidebar, which are
/// not content pages.
pub(crate) fn is_aux_page(rel: &str) -> bool {
    matches!(rel.rsplit('/').next(), Some("404.html" | "toc.html"))
}

/// Returns the clean path of the page at `rel`, relative to the site root:
/// `docs/guides/publish.html` is `docs/guides/publish`, `index.html` is ``.
pub(crate) fn clean_path(rel: &str) -> String {
    let rel = rel.strip_suffix(".html").unwrap_or(rel);
    match rel.strip_suffix("index") {
        Some(dir) if dir.is_empty() || dir.ends_with('/') => dir.to_string(),
        _ => rel.to_string(),
    }
}

/// Escapes `text` for a double-quoted HTML attribute.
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
    format!("{}\u{2026}", out.trim_end_matches([',', ';', ':', '.']))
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
    const NOINDEX: &str = "\n<meta name=\"robots\" content=\"noindex\">";
    if is_aux_page(rel) {
        return page.replacen("</head>", &format!("{NOINDEX}\n</head>"), 1);
    }
    let robots = if site.noindex { NOINDEX } else { "" };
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
        assert!(!Site::new("https://iroh.live", false, true).noindex);
        assert!(Site::new("https://iroh.live/", true, true).noindex);
        assert_eq!(
            Site::new("https://iroh.live", false, true).url,
            "https://iroh.live/"
        );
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

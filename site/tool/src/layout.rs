//! The parts of a page that mdBook's template data cannot render: the
//! header on the pages that mdBook does not build, the active tab, the
//! breadcrumb, the "On this page" list and the code block labels.
//!
//! `theme/index.hbs` leaves `<!-- irl:... -->` markers for them, and
//! `theme/header.hbs` is the one copy of the header.

use std::path::Path;

use anyhow::Result;
use fs_err as fs;
use pulldown_cmark::{Event, HeadingLevel, Parser, Tag, TagEnd};
use regex::{Captures, Regex};

/// One chapter of `SUMMARY.md`, with where it sits.
#[derive(Debug, Clone)]
pub(crate) struct Chapter {
    /// The page, relative to `docs/`, such as `guides/publish.md`.
    path: String,
    /// The part title above it in the sidebar, such as "Guides".
    part: Option<String>,
    /// The chapter it is nested under: its name, and its page if it has one.
    parent: Option<(String, Option<String>)>,
}

/// Reads the chapters of `docs/SUMMARY.md` in order.
pub(crate) fn summary(docs: &Path) -> Result<Vec<Chapter>> {
    let text = fs::read_to_string(docs.join("SUMMARY.md"))?;
    let mut chapters = Vec::new();
    let mut part: Option<String> = None;
    let mut title_seen = false;
    // The name and page of each list item that encloses the current one.
    let mut items: Vec<Option<(String, Option<String>)>> = Vec::new();
    let mut heading: Option<String> = None;
    let mut link: Option<(String, String)> = None;
    for event in Parser::new(&text) {
        match event {
            Event::Start(Tag::Heading {
                level: HeadingLevel::H1,
                ..
            }) => heading = Some(String::new()),
            Event::End(TagEnd::Heading(HeadingLevel::H1)) => {
                let text = heading.take().unwrap_or_default();
                // The first heading is the summary's own title, the rest are parts.
                if std::mem::replace(&mut title_seen, true) {
                    part = Some(text);
                }
            }
            Event::Start(Tag::Item) => items.push(None),
            Event::End(TagEnd::Item) => {
                items.pop();
            }
            Event::Start(Tag::Link { dest_url, .. }) => {
                link = Some((dest_url.to_string(), String::new()))
            }
            Event::End(TagEnd::Link) => {
                let Some((dest, name)) = link.take() else {
                    continue;
                };
                let page = (!dest.is_empty()).then(|| dest.clone());
                let parent = items.iter().rev().nth(1).cloned().flatten();
                if let Some(item) = items.last_mut() {
                    *item = Some((name, page.clone()));
                }
                if let Some(path) = page {
                    chapters.push(Chapter {
                        path,
                        part: part.clone(),
                        parent,
                    });
                }
            }
            Event::Text(t) | Event::Code(t) => {
                if let Some((_, name)) = link.as_mut() {
                    name.push_str(&t);
                } else if let Some(h) = heading.as_mut() {
                    h.push_str(&t);
                }
            }
            _ => {}
        }
    }
    Ok(chapters)
}

/// Returns the first chapter's page as `.html`, relative to `docs/`.
pub(crate) fn first_page(chapters: &[Chapter]) -> Option<String> {
    chapters.first().map(|c| c.path.replace(".md", ".html"))
}

/// Escapes `text` for an HTML text node.
pub(crate) fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Returns the header for a page outside the docs, whose path to the docs is
/// `path_to_root`, without the parts that only the docs have.
fn header(site: &Path, path_to_root: &str) -> Result<String> {
    let template = fs::read_to_string(site.join("theme/header.hbs"))?;
    let docs_only = Regex::new(r"(?s)\s*<!-- docs-only -->.*?<!-- /docs-only -->").unwrap();
    Ok(docs_only
        .replace_all(&template, "")
        .replace("{{ path_to_root }}", path_to_root))
}

/// Fills the theme script and the header into a page outside the docs, whose
/// path to the docs is `path_to_root`.
///
/// The `<!-- theme-init -->` marker gets `theme/head.hbs`, the same script
/// that mdBook puts into every docs page, and `<!-- site-header -->` gets
/// [`header`].
pub(crate) fn outside_page(site: &Path, page: &str, path_to_root: &str) -> Result<String> {
    let head = fs::read_to_string(site.join("theme/head.hbs"))?;
    let page = fill_marker(page, "<!-- theme-init -->", &head)?;
    fill_marker(&page, "<!-- site-header -->", &header(site, path_to_root)?)
}

/// Replaces the one `marker` in `page` with `content`.
pub(crate) fn fill_marker(page: &str, marker: &str, content: &str) -> Result<String> {
    anyhow::ensure!(page.contains(marker), "the page has no {marker} marker");
    Ok(page.replacen(marker, content, 1))
}

/// Points each header tab at a page that exists, and marks the tab of the
/// page at `rel` (relative to the site root) as current.
///
/// A tab links to its section's directory. If the section has no index
/// page, the tab links to the section's first chapter instead.
pub(crate) fn tabs(text: &str, rel: &str, out: &Path, chapters: &[Chapter]) -> String {
    let tab = Regex::new(r#"<a class="tab" data-tab="([\w-]+)" href="([^"]*)">"#).unwrap();
    let names: Vec<String> = tab.captures_iter(text).map(|c| c[1].to_string()).collect();
    let current = match rel.strip_prefix("docs/") {
        Some(page) => {
            let section = page.split('/').next().unwrap_or_default();
            if page.contains('/') && names.iter().any(|n| n == section) {
                section
            } else {
                "docs"
            }
        }
        None if rel == "api/index.html" => "api",
        None => "",
    };
    tab.replace_all(text, |c: &Captures<'_>| {
        let (name, mut href) = (&c[1], c[2].to_string());
        let dir = format!("{name}/");
        let first = chapters.iter().find(|ch| ch.path.starts_with(&dir));
        if let Some(first) = first
            && href.ends_with(&dir)
            && !out.join("docs").join(&dir).join("index.html").exists()
        {
            href = format!(
                "{}{}",
                &href[..href.len() - dir.len()],
                first.path.replace(".md", ".html")
            );
        }
        let aria = if name == current {
            r#" aria-current="page""#
        } else {
            ""
        };
        format!(r#"<a class="tab" data-tab="{name}" href="{href}"{aria}>"#)
    })
    .into_owned()
}

/// Fills the breadcrumb, the section eyebrow and "On this page" of a docs
/// page at `page` (relative to `docs/`), and labels its code blocks.
pub(crate) fn docs_page(text: &str, page: &str, chapters: &[Chapter]) -> String {
    let md = page.replace(".html", ".md");
    let chapter = if md == "index.md" {
        chapters.first()
    } else {
        chapters.iter().find(|c| c.path == md)
    };
    let to_root = "../".repeat(page.matches('/').count());
    let mut crumbs = String::new();
    let mut eyebrow = String::new();
    if let Some(chapter) = chapter {
        if let Some(part) = &chapter.part {
            crumbs += &format!("<span>/</span><span>{}</span>", escape(part));
            eyebrow = format!(r#"<p class="irl-eyebrow">{}</p>"#, escape(part));
        }
        match &chapter.parent {
            Some((name, Some(path))) => {
                let href = format!("{to_root}{}", path.replace(".md", ".html"));
                crumbs += &format!(r#"<span>/</span><a href="{href}">{}</a>"#, escape(name));
            }
            Some((name, None)) => crumbs += &format!("<span>/</span><span>{}</span>", escape(name)),
            None => {}
        }
    }
    let text = text
        .replacen("<!-- irl:crumbs -->", &crumbs, 1)
        .replacen("<!-- irl:eyebrow -->", &eyebrow, 1)
        .replacen("<!-- irl:toc -->", &on_this_page(text), 1);
    code_labels(&text)
}

/// Returns the "On this page" list of the page's h2 and h3 headings.
fn on_this_page(text: &str) -> String {
    let heading =
        Regex::new(r##"<h([23]) id="([^"]+)"><a class="header" href="#[^"]*">(.*?)</a></h[23]>"##)
            .unwrap();
    let items: String = heading
        .captures_iter(text)
        .map(|c| {
            format!(
                r##"<li class="irl-toc-h{}"><a href="#{}">{}</a></li>"##,
                &c[1], &c[2], &c[3]
            )
        })
        .collect();
    if items.is_empty() {
        return String::new();
    }
    let icon = r#"<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M4 6h16M4 12h16M4 18h16"/></svg>"#;
    format!(r#"<div class="irl-toc-heading">{icon}On this page</div><ol>{items}</ol>"#)
}

/// Gives each code block a `data-lang` label, which the CSS shows above it.
fn code_labels(text: &str) -> String {
    let pre = Regex::new(r#"<pre><code(?: class="language-([\w+-]+)[^"]*")?>"#).unwrap();
    pre.replace_all(text, |c: &Captures<'_>| {
        let label = match c.get(1).map_or("text", |m| m.as_str()) {
            "sh" | "bash" | "shell" | "console" => "terminal",
            other => other,
        };
        format!(r#"<pre data-lang="{label}">{}"#, &c[0]["<pre>".len()..])
    })
    .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_parts_and_parents() {
        let dir = std::env::temp_dir().join(format!("site-summary-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SUMMARY.md"),
            "# Summary\n\n[Intro](intro.md)\n\n# Guides\n\n- [Media]()\n  - [Publish](guides/publish.md)\n\
             - [Watch](guides/watch.md)\n",
        )
        .unwrap();
        let chapters = summary(&dir).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(chapters.len(), 3);
        assert_eq!(chapters[0].part, None);
        assert_eq!(chapters[1].part.as_deref(), Some("Guides"));
        assert_eq!(chapters[1].parent, Some(("Media".to_string(), None)));
        assert_eq!(chapters[2].parent, None);
    }

    #[test]
    fn labels_code() {
        let out = code_labels(
            r#"<pre><code class="language-sh">a</code></pre><pre><code>b</code></pre>"#,
        );
        assert_eq!(
            out,
            r#"<pre data-lang="terminal"><code class="language-sh">a</code></pre><pre data-lang="text"><code>b</code></pre>"#
        );
    }
}

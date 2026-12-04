//! The post-build step over the built site, and the checks of the result.
//!
//! The post-build step gives the site clean URLs: every internal link drops
//! `.html`, and a link to `index.html` names its directory. Vercel (with
//! `cleanUrls`) serves `foo.html` at `/foo`, and `site serve` does the same.
//! rustdoc's pages under `api/` keep their own links. Only the
//! `api/index.html` page is ours.

use std::{
    collections::{HashMap, HashSet},
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use fs_err as fs;
use regex::Regex;

use crate::{
    highlight,
    layout::{self, Chapter},
    markdown::{has_scheme, normpath},
    seo::{self, Site},
};

/// mdBook's sidebar script resolves the current page to `index.html` and
/// compares it with the sidebar links. With clean URLs both drop `.html`.
const TOC_PATCHES: &[(&str, &str)] = &[
    (
        "current_page += 'index.html';",
        "current_page = current_page.replace(/\\.html$/, '').replace(/\\/index$/, '/');",
    ),
    (
        "if (current_page.endsWith('/')) {",
        "if (current_page.endsWith('.html') || current_page.endsWith('/index')) {",
    ),
    (
        "current_page.endsWith('/index.html'))",
        "current_page.endsWith('/'))",
    ),
];

/// Returns an internal `url` without `.html` and with `dir/..` resolved, or
/// `None` if it is external or has no path.
fn clean_url(url: &str) -> Option<String> {
    if url.starts_with("//") || has_scheme(url) {
        return None;
    }
    let split = url.find(['?', '#']).unwrap_or(url.len());
    let (path, rest) = url.split_at(split);
    if path.is_empty() && !rest.is_empty() {
        return None;
    }
    let dir = path.is_empty() || path.ends_with('/');
    let path = path.strip_suffix(".html").unwrap_or(path);
    let (path, dir) = match path.strip_suffix("index") {
        Some(parent) if parent.is_empty() || parent.ends_with('/') => (parent, true),
        _ => (path, dir),
    };
    let segments = normpath(path);
    let absolute = if path.starts_with('/') { "/" } else { "" };
    let mut clean = format!("{absolute}{segments}");
    if dir && !segments.is_empty() {
        clean.push('/');
    }
    if clean.is_empty() {
        clean.push_str("./");
    }
    Some(format!("{clean}{rest}"))
}

/// Matches an `href` attribute, with the URL as the second group.
fn href_regex() -> Regex {
    Regex::new(r#"(\shref=")([^"]*)(")"#).unwrap()
}

/// Cleans the links of the page at `rel` (relative to the site root). A build
/// without the API docs points its links into `api/` at the production site.
fn rewrite_hrefs(text: &str, rel: &str, site: &Site) -> String {
    let dir = rel.rsplit_once('/').map_or("", |(dir, _)| dir);
    href_regex()
        .replace_all(text, |c: &regex::Captures<'_>| {
            let Some(mut url) = clean_url(&c[2]) else {
                return c[0].to_string();
            };
            if !site.api && !url.starts_with('/') {
                let joined = if dir.is_empty() {
                    Some(url.clone())
                } else {
                    clean_url(&format!("{dir}/{url}"))
                };
                if let Some(path) = joined.filter(|p| p.starts_with("api/")) {
                    url = format!("{}{path}", site.url);
                }
            }
            format!("{}{url}{}", &c[1], &c[3])
        })
        .into_owned()
}

/// Cleans every `href` in `text`, as [`clean_url`] does.
fn clean_hrefs(text: &str) -> String {
    href_regex()
        .replace_all(text, |c: &regex::Captures<'_>| {
            let url = clean_url(&c[2]).unwrap_or_else(|| c[2].to_string());
            format!("{}{url}{}", &c[1], &c[3])
        })
        .into_owned()
}

/// Returns the HTML files under `dir`, relative to it, sorted.
fn html_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file() && e.path().extension().is_some_and(|x| x == "html"))
        .map(|e| e.path().strip_prefix(dir).unwrap().to_path_buf())
        .collect();
    files.sort();
    files
}

/// Returns true for the pages that rustdoc wrote: everything in `api/` but its index.
fn is_rustdoc(rel: &Path) -> bool {
    rel.starts_with("api") && rel != Path::new("api/index.html")
}

/// Fills in the parts of each page that `layout` renders, and rewrites the
/// built site in `out` to clean URLs.
pub(crate) fn post_build(out: &Path, chapters: &[Chapter], site: &Site) -> Result<()> {
    // The front page, then every docs page, by clean path.
    let mut sitemap = vec![String::new()];
    for rel in html_files(out).into_iter().filter(|r| !is_rustdoc(r)) {
        let path = out.join(&rel);
        let rel = rel.to_string_lossy().replace('\\', "/");
        let mut text = layout::tabs(&fs::read_to_string(&path)?, &rel, out, chapters);
        if let Some(page) = rel.strip_prefix("docs/") {
            text = layout::docs_page(&highlight::docs_page(&text), page, chapters);
        }
        // mdBook's docs/index.html is a copy of the first chapter.
        let canonical = match layout::first_page(chapters) {
            Some(first) if rel == "docs/index.html" => seo::clean_path(&format!("docs/{first}")),
            _ => seo::clean_path(&rel),
        };
        if rel.starts_with("docs/") && rel != "docs/index.html" && !seo::is_aux_page(&rel) {
            sitemap.push(canonical.clone());
        }
        let text = seo::head(&text, &rel, &canonical, site);
        fs::write(&path, rewrite_hrefs(&text, &rel, site))?;
    }
    seo::sitemap(out, &sitemap, site)?;
    let docs = out.join("docs");
    let mut patched = (false, false);
    for entry in fs::read_dir(&docs)? {
        let path = entry?.path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name.starts_with("toc-") && name.ends_with(".js") {
            let mut text = clean_hrefs(&fs::read_to_string(&path)?);
            for (from, to) in TOC_PATCHES {
                ensure!(
                    text.contains(from),
                    "{name} has no `{from}`: update TOC_PATCHES for this mdBook"
                );
                text = text.replacen(from, to, 1);
            }
            fs::write(&path, text)?;
            patched.0 = true;
        } else if name.starts_with("searchindex-") && name.ends_with(".js") {
            fs::write(&path, clean_search_index(&fs::read_to_string(&path)?)?)?;
            patched.1 = true;
        } else if ["highlight-", "tomorrow-night-", "ayu-highlight-"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            // highlight.js and its themes: `site build` highlights the code.
            fs::remove_file(&path)?;
        }
    }
    ensure!(
        patched.0 && patched.1,
        "docs/ has no toc-*.js or searchindex-*.js: did mdBook change?"
    );
    Ok(())
}

/// Drops `.html` from the `doc_urls` of mdBook's search index, which the
/// search results link to.
fn clean_search_index(text: &str) -> Result<String> {
    let start = text
        .find(r#""doc_urls":["#)
        .context("search index has no doc_urls")?;
    let end = start + text[start..].find(']').context("doc_urls is not closed")?;
    let urls = Regex::new(r#""([^"]*)""#).unwrap().replace_all(
        &text[start..end],
        |c: &regex::Captures<'_>| {
            format!(
                "\"{}\"",
                clean_url(&c[1]).unwrap_or_else(|| c[1].to_string())
            )
        },
    );
    Ok(format!("{}{urls}{}", &text[..start], &text[end..]))
}

/// The ids and outgoing links of one page.
#[derive(Debug, Default)]
struct Page {
    ids: HashSet<String>,
    links: Vec<String>,
}

/// Collects the ids and the link targets of a page.
fn parse(text: &str) -> Page {
    let id = Regex::new(r#"\s(?:id|name)="([^"]*)""#).unwrap();
    let tag = Regex::new(r#"<(?:a|img|link|script)\s[^>]*>"#).unwrap();
    let link = Regex::new(r#"\s(?:href|src)="([^"]*)""#).unwrap();
    Page {
        ids: id.captures_iter(text).map(|c| c[1].to_string()).collect(),
        links: tag
            .find_iter(text)
            .filter_map(|t| link.captures(t.as_str()))
            .map(|c| c[1].replace("&amp;", "&"))
            .collect(),
    }
}

/// Decodes the `%XX` escapes of a URL path, leaving malformed ones as they are.
pub(crate) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(b)) => {
                out.push(b);
                i += 3;
            }
            (b, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Resolves `.` and `..` without touching the file system.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

/// Returns the file that a server with clean URLs sends for `target`, if any.
pub(crate) fn resolve(target: &Path) -> Option<PathBuf> {
    if target.is_dir() {
        Some(target.join("index.html")).filter(|p| p.is_file())
    } else if target.is_file() {
        Some(target.to_path_buf())
    } else {
        let mut html = target.as_os_str().to_owned();
        html.push(".html");
        Some(PathBuf::from(html)).filter(|p| p.is_file())
    }
}

/// Returns the first visible use of the word "book" in a page, if any.
fn visible_book(text: &str) -> Option<String> {
    let hidden = Regex::new(r"(?s)<script.*?</script>|<style.*?</style>|<!--.*?-->").unwrap();
    let text = hidden.replace_all(text, "");
    let visible = Regex::new(
        r#"(?i)>[^<]*\bbook\b[^<]*<|(?:placeholder|title|aria-label|alt)="[^"]*\bbook\b[^"]*""#,
    )
    .unwrap();
    visible
        .find(&text)
        .map(|m| m.as_str().trim_matches(['<', '>']).trim().to_string())
}

/// Checks the links between the pages of the built site in `dir`.
///
/// Reports relative links whose target is missing, `#fragment`s that name no
/// id, internal links that still end in `.html`, and the word "book" in the
/// visible text of the docs. rustdoc's pages under `api/` are only checked as
/// link targets. If the site has API docs, also checks that they link to
/// docs.rs and to the moq crates documented next to them.
pub(crate) fn check(dir: &Path) -> Result<()> {
    ensure!(
        dir.is_dir(),
        "{} does not exist; run `site build` first",
        dir.display()
    );
    for file in ["sitemap.xml", "robots.txt", "assets/site.css"] {
        ensure!(dir.join(file).is_file(), "the built site has no {file}");
    }
    let api = dir.join("api");
    let has_api = api.is_dir();
    let files = html_files(dir);
    let mut pages: HashMap<PathBuf, Page> = HashMap::new();
    for rel in &files {
        if !is_rustdoc(rel) {
            pages.insert(dir.join(rel), parse(&fs::read_to_string(dir.join(rel))?));
        }
    }
    let mut problems = Vec::new();
    let mut links = 0;
    for rel in files.iter().filter(|r| !is_rustdoc(r)) {
        let path = dir.join(rel);
        // 404.html uses absolute URLs below its `<base>`.
        if seo::is_aux_page(&rel.to_string_lossy()) {
            continue;
        }
        let text = fs::read_to_string(&path)?;
        if let Some(found) = visible_book(&text) {
            problems.push(format!("{}: visible \"book\": {found}", rel.display()));
        }
        if !text.contains(r#"<link rel="canonical""#)
            || !text.contains(r#"<meta property="og:description""#)
        {
            problems.push(format!(
                "{}: no canonical link or Open Graph tags",
                rel.display()
            ));
        }
        for link in &pages[&path].links {
            if link.starts_with("//") || has_scheme(link) {
                continue;
            }
            links += 1;
            let (url, fragment) = link.split_once('#').unwrap_or((link, ""));
            let url = url.split('?').next().unwrap_or_default();
            if url.ends_with(".html") {
                problems.push(format!("{}: not a clean URL: {link}", rel.display()));
            }
            let target = if url.is_empty() {
                path.clone()
            } else {
                normalize(&path.parent().unwrap().join(percent_decode(url)))
            };
            if !has_api && target.starts_with(&api) {
                continue;
            }
            match resolve(&target) {
                None => problems.push(format!("{}: missing {link}", rel.display())),
                Some(file) => {
                    let ids = pages.get(&file).map(|p| &p.ids);
                    if !fragment.is_empty() && ids.is_some_and(|ids| !ids.contains(fragment)) {
                        problems.push(format!("{}: no anchor {link}", rel.display()));
                    }
                }
            }
        }
    }
    if has_api {
        problems.extend(check_api_links(&api)?);
    }
    for p in &problems {
        println!("{p}");
    }
    let api_note = if has_api {
        ""
    } else {
        " (no API docs, links into api/ skipped)"
    };
    println!(
        "check-html: {} pages, {links} links, {} problems{api_note}",
        pages.len(),
        problems.len()
    );
    if !problems.is_empty() {
        bail!("{} problems in the built site", problems.len());
    }
    Ok(())
}

/// Checks that rustdoc linked `iroh` to docs.rs and `moq_net` to its local copy.
fn check_api_links(api: &Path) -> Result<Vec<String>> {
    let docs_rs = Regex::new(r#"href="https://docs\.rs/iroh/"#).unwrap();
    let moq_net = Regex::new(r#"href="(?:\.\./)+moq_net/"#).unwrap();
    let (mut found_docs_rs, mut found_moq) = (false, false);
    for rel in html_files(&api.join("iroh_live")) {
        let text = fs::read_to_string(api.join("iroh_live").join(rel))?;
        found_docs_rs |= docs_rs.is_match(&text);
        found_moq |= moq_net.is_match(&text);
        if found_docs_rs && found_moq {
            return Ok(Vec::new());
        }
    }
    let mut problems = Vec::new();
    if !found_docs_rs {
        problems.push(
            "api/iroh_live/ has no link to https://docs.rs/iroh/ (is -Zrustdoc-map on?)"
                .to_string(),
        );
    }
    if !found_moq {
        problems.push("api/iroh_live/ has no relative link into api/moq_net/".to_string());
    }
    Ok(problems)
}

#[cfg(test)]
mod tests {
    use super::clean_url;

    #[test]
    fn cleans_internal_urls() {
        assert_eq!(clean_url("foo.html").as_deref(), Some("foo"));
        assert_eq!(
            clean_url("../guides/publish.html#with-irl").as_deref(),
            Some("../guides/publish#with-irl")
        );
        assert_eq!(clean_url("index.html").as_deref(), Some("./"));
        assert_eq!(clean_url("../index.html").as_deref(), Some("../"));
        assert_eq!(clean_url("api/index.html?x#y").as_deref(), Some("api/?x#y"));
        assert_eq!(clean_url("reindex.html").as_deref(), Some("reindex"));
        assert_eq!(clean_url("https://x.dev/a.html"), None);
        assert_eq!(clean_url("#top"), None);
        assert_eq!(clean_url("style.css").as_deref(), Some("style.css"));
        assert_eq!(clean_url("docs/../api/").as_deref(), Some("api/"));
        assert_eq!(clean_url("docs/").as_deref(), Some("docs/"));
        assert_eq!(clean_url("").as_deref(), Some("./"));
        assert_eq!(clean_url("../docs/../").as_deref(), Some("../"));
    }
}

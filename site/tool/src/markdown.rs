//! Markdown: the link checker, the mdBook preprocessor and the front page snippets.

use std::{
    collections::{HashMap, HashSet},
    io,
    ops::Range,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail, ensure};
use fs_err as fs;
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use regex::Regex;

/// Returns a Markdown parser with the extensions that GitHub and mdBook share.
fn parser(text: &str) -> Parser<'_> {
    Parser::new_ext(
        text,
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_FOOTNOTES,
    )
}

/// Returns every Markdown file under `root` that git tracks or does not ignore, sorted.
///
/// The ignore rules leave out build output, dependencies and local notes.
pub(crate) fn markdown_files(root: &Path) -> Result<Vec<PathBuf>> {
    let output = Command::new("git")
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .args(["--", "*.md"])
        .current_dir(root)
        .output()
        .context("running git ls-files")?;
    ensure!(
        output.status.success(),
        "git ls-files failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut files: Vec<PathBuf> = output
        .stdout
        .split(|&b| b == 0)
        .filter(|name| !name.is_empty())
        .map(|name| root.join(String::from_utf8_lossy(name).as_ref()))
        // A tracked file that was deleted in the worktree is still listed.
        .filter(|path| path.is_file())
        .collect();
    files.sort();
    files.dedup();
    Ok(files)
}

/// Returns true if `url` starts with a scheme such as `https:` or `mailto:`.
pub(crate) fn has_scheme(url: &str) -> bool {
    let scheme = url.split(':').next().unwrap_or_default();
    url.contains(':')
        && scheme.starts_with(|c: char| c.is_ascii_lowercase())
        && scheme
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "+.-".contains(c))
}

/// Returns the GitHub anchor of a heading: lowercase, punctuation other than
/// `-` and `_` dropped, spaces turned into `-`.
fn slug(heading: &str) -> String {
    heading
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ' '))
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
}

/// Returns the anchors of the headings in `text`, with GitHub's `-1` suffixes for duplicates.
fn anchors(text: &str) -> HashSet<String> {
    let (mut found, mut seen) = (HashSet::new(), HashMap::<String, usize>::new());
    let mut heading: Option<String> = None;
    for event in parser(text) {
        match event {
            Event::Start(Tag::Heading { .. }) => heading = Some(String::new()),
            Event::Text(t) | Event::Code(t) => {
                if let Some(h) = heading.as_mut() {
                    h.push_str(&t);
                }
            }
            Event::End(TagEnd::Heading(_)) => {
                let base = slug(&heading.take().unwrap_or_default());
                let count = seen.entry(base.clone()).or_default();
                found.insert(if *count == 0 {
                    base.clone()
                } else {
                    format!("{base}-{count}")
                });
                *count += 1;
            }
            _ => {}
        }
    }
    found
}

/// Checks that every relative link in the repository's Markdown names an
/// existing file, and that its `#anchor` matches a heading of that file.
pub(crate) fn check_md(root: &Path) -> Result<()> {
    let mut cache: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    let (mut checked, mut broken) = (0, 0);
    for path in markdown_files(root)? {
        let text = fs::read_to_string(&path)?;
        for (event, range) in parser(&text).into_offset_iter() {
            let (Event::Start(Tag::Link { dest_url, .. })
            | Event::Start(Tag::Image { dest_url, .. })) = event
            else {
                continue;
            };
            if dest_url.is_empty() || has_scheme(&dest_url) {
                continue;
            }
            checked += 1;
            let (file, anchor) = dest_url.split_once('#').unwrap_or((&dest_url, ""));
            let linked = match path.parent() {
                Some(dir) if !file.is_empty() => dir.join(file),
                _ => path.clone(),
            };
            let line = text[..range.start].matches('\n').count() + 1;
            let at = format!(
                "{}:{line}",
                path.strip_prefix(root).unwrap_or(&path).display()
            );
            if !linked.exists() {
                println!("{at}: missing file {dest_url}");
                broken += 1;
            } else if !anchor.is_empty() && linked.extension().is_some_and(|x| x == "md") {
                let linked = linked.canonicalize()?;
                if !cache.contains_key(&linked) {
                    cache.insert(linked.clone(), anchors(&fs::read_to_string(&linked)?));
                }
                if !cache[&linked].contains(anchor) {
                    println!("{at}: missing anchor {dest_url}");
                    broken += 1;
                }
            }
        }
    }
    println!("check-md: {checked} relative links checked, {broken} broken");
    if broken > 0 {
        bail!("{broken} broken Markdown links");
    }
    Ok(())
}

/// Returns the source ranges of fenced, indented and inline code in `text`.
fn code_ranges(text: &str) -> Vec<Range<usize>> {
    parser(text)
        .into_offset_iter()
        .filter(|(e, _)| matches!(e, Event::Start(Tag::CodeBlock(_)) | Event::Code(_)))
        .map(|(_, r)| r)
        .collect()
}

/// Returns the code blocks of a Markdown page in `lang`, in order. A block
/// counts if the first word of its info string is `lang`, such as `rust` in
/// `rust,no_run`.
fn code_blocks(text: &str, lang: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut current: Option<String> = None;
    for event in parser(text) {
        match event {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info)))
                if info.split([',', ' ']).next() == Some(lang) =>
            {
                current = Some(String::new())
            }
            Event::Text(t) => {
                if let Some(c) = current.as_mut() {
                    c.push_str(&t)
                }
            }
            Event::End(TagEnd::CodeBlock) => blocks.extend(current.take()),
            _ => {}
        }
    }
    blocks
}

/// Replaces each `<!-- snippet: PAGE N [LANG] -->` in `html` with the N-th
/// (1-based) code block in LANG (default `rust`) of `docs/PAGE`, escaped.
///
/// Rust blocks lose the lines that rustdoc hides. The doc-tests crate
/// compiles the Rust blocks and the `irl` parse test checks the shell
/// blocks, so the front page shows code that works.
pub(crate) fn fill_snippets(html: &str, docs: &Path) -> Result<String> {
    let marker = Regex::new(r"<!-- snippet: (\S+) (\d+)(?: (\w+))? -->").unwrap();
    let mut out = String::new();
    let mut last = 0;
    for caps in marker.captures_iter(html) {
        let (page, n) = (&caps[1], caps[2].parse::<usize>()?);
        let lang = caps.get(3).map_or("rust", |m| m.as_str());
        let source = fs::read_to_string(docs.join(page))?;
        let blocks = code_blocks(&source, lang);
        let Some(block) = n.checked_sub(1).and_then(|i| blocks.get(i)) else {
            bail!("docs/{page} has {} `{lang}` blocks, not {n}", blocks.len());
        };
        let hidden =
            |l: &&str| lang == "rust" && (l.trim() == "#" || l.trim_start().starts_with("# "));
        let code: Vec<&str> = block.lines().filter(|l| !hidden(l)).collect();
        let whole = caps.get(0).unwrap();
        out.push_str(&html[last..whole.start()]);
        out.push_str(
            &code
                .join("\n")
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;"),
        );
        last = whole.end();
    }
    out.push_str(&html[last..]);
    Ok(out)
}

/// Resolves `.` and `..` in a slash-separated path, keeping `..` that leave the root.
pub(crate) fn normpath(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." if out.last().is_some_and(|s| *s != "..") => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    out.join("/")
}

/// The URLs that [`preprocess`] rewrites links against.
struct Urls<'a> {
    /// The published site, with a trailing slash.
    site: &'a str,
    /// The GitHub repository, without a trailing slash.
    repo: &'a str,
}

/// Rewrites one link target of the chapter in `dir`. See [`preprocess`].
fn rewrite_target(
    target: &str,
    urls: &Urls<'_>,
    dir: &str,
    chapters: &HashSet<String>,
) -> Option<String> {
    if let Some(rest) = target.strip_prefix(urls.site) {
        // The chapter's page is at `docs/<dir>/`, one level below the site root.
        let depth = dir.split('/').filter(|p| !p.is_empty()).count() + 1;
        return Some(format!("{}{rest}", "../".repeat(depth)));
    }
    if has_scheme(target) || target.starts_with(['#', '/']) {
        return None;
    }
    let (path, fragment) = target
        .split_once('#')
        .map_or((target, None), |(p, f)| (p, Some(f)));
    let resolved = normpath(&format!("{dir}/{path}"));
    if !resolved.starts_with("../") && (!resolved.ends_with(".md") || chapters.contains(&resolved))
    {
        return None;
    }
    let repo_path = normpath(&format!("docs/{resolved}"));
    let kind = if repo_path
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .contains('.')
    {
        "blob"
    } else {
        "tree"
    };
    let fragment = fragment.map(|f| format!("#{f}")).unwrap_or_default();
    Some(format!("{}/{kind}/main/{repo_path}{fragment}", urls.repo))
}

/// Rewrites the links of one chapter outside code. See [`preprocess`].
fn rewrite_links(text: &str, urls: &Urls<'_>, dir: &str, chapters: &HashSet<String>) -> String {
    let inline = Regex::new(r"\]\(([^)\s]+)\)").unwrap();
    let refdef = Regex::new(r"(?m)^ {0,3}\[[^\]]+\]:[ \t]*(\S+)").unwrap();
    let code = code_ranges(text);
    let mut edits: Vec<(Range<usize>, String)> = inline
        .captures_iter(text)
        .chain(refdef.captures_iter(text))
        .map(|c| c.get(1).unwrap())
        .filter(|m| !code.iter().any(|r| r.contains(&m.start())))
        .filter_map(|m| Some((m.range(), rewrite_target(m.as_str(), urls, dir, chapters)?)))
        .collect();
    edits.sort_by_key(|(r, _)| r.start);
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (range, new) in edits {
        out.push_str(&text[last..range.start]);
        out.push_str(&new);
        last = range.end;
    }
    out.push_str(&text[last..]);
    out
}

/// Runs the mdBook preprocessor: reads the book from stdin and writes it back.
///
/// The pages link to examples and crate directories with relative paths such
/// as `../../iroh-live/examples/moq_only.rs`, which work on GitHub but point
/// outside the site. This rewrites every relative link that leaves `docs/`,
/// or names a Markdown file that is not a chapter, to a URL on `main` of the
/// `git-repository-url` in `book.toml`.
/// Links to the published site at `SITE_URL`, such as the API docs, become
/// relative links, so that they work under any base path and the link checker
/// sees them.
pub(crate) fn preprocess() -> Result<()> {
    let (ctx, mut book) = mdbook_preprocessor::parse_input(io::stdin())?;
    let repo: String = ctx
        .config
        .get("output.html.git-repository-url")?
        .context("book.toml sets no output.html.git-repository-url")?;
    let site = std::env::var("SITE_URL").unwrap_or_else(|_| crate::seo::DEFAULT_URL.into());
    let site = format!("{}/", site.trim_end_matches('/'));
    let urls = Urls {
        site: &site,
        repo: repo.trim_end_matches('/'),
    };
    let slash = |p: &Path| p.to_string_lossy().replace('\\', "/");
    let chapters: HashSet<String> = book
        .chapters()
        .filter_map(|c| c.path.as_deref())
        .map(slash)
        .collect();
    book.for_each_chapter_mut(|chapter| {
        if let Some(path) = &chapter.path {
            let dir = path.parent().map(slash).unwrap_or_default();
            chapter.content = rewrite_links(&chapter.content, &urls, &dir, &chapters);
        }
    });
    serde_json::to_writer(io::stdout(), &book)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_links_outside_code() {
        let chapters = HashSet::from(["guides/publish.md".to_string()]);
        let text = "[a](../../iroh-live/examples/x.rs) [b](publish.md#x) `[c](../../y.rs)`\n\
                    [api](https://iroh.live/api/iroh_live/)\n\
                    ```\n[d](../../z.rs)\n```\n[e]: ../SUMMARY.md\n";
        let urls = Urls {
            site: "https://iroh.live/",
            repo: "https://github.com/n0-computer/iroh-live",
        };
        let out = rewrite_links(text, &urls, "guides", &chapters);
        assert!(out.contains(
            "[a](https://github.com/n0-computer/iroh-live/blob/main/iroh-live/examples/x.rs)"
        ));
        assert!(out.contains("[b](publish.md#x)"));
        assert!(out.contains("`[c](../../y.rs)`"));
        assert!(out.contains("[api](../../api/iroh_live/)"));
        assert!(out.contains("[d](../../z.rs)"));
        assert!(
            out.contains("[e]: https://github.com/n0-computer/iroh-live/blob/main/docs/SUMMARY.md")
        );
    }

    #[test]
    fn slugs_follow_github() {
        let a = anchors("# Hello, `World`!\n## Hello world\n## Hello world\n");
        assert!(
            a.contains("hello-world") && a.contains("hello-world-1") && a.contains("hello-world-2")
        );
    }
}

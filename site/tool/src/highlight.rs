//! Syntax highlighting at build time, with tree-sitter.
//!
//! Every code block of the docs and the front page goes through
//! [`highlight`]. tree-sitter parses it with the language's grammar, and the
//! grammar's bundled highlights query names each token, such as `function`
//! or `type.builtin`. [`NAMES`] maps those names to one class each, such as
//! `sx-function`, and `theme/site.css` gives the classes the code colours of
//! each theme, so no highlighter runs in the browser.

use std::{collections::HashMap, sync::LazyLock};

use regex::{Captures, Regex};
use tree_sitter_highlight::{HighlightConfiguration, HighlightEvent, Highlighter};

/// The highlight names the grammars' queries use, and the class of each.
///
/// tree-sitter matches a capture to the longest listed prefix, so
/// `comment.documentation` takes the class of `comment`. A name with an
/// empty class stays plain text. The Rust query calls every capitalized
/// identifier a `constructor`, such as `Ok` or a type in a `use` list, so
/// those take the type colour.
const NAMES: &[(&str, &str)] = &[
    ("attribute", "macro"),
    ("boolean", "number"),
    ("comment", "comment"),
    ("constant", "number"),
    ("constructor", "type"),
    ("embedded", ""),
    ("escape", "macro"),
    ("function", "function"),
    ("function.macro", "macro"),
    ("keyword", "keyword"),
    ("label", "property"),
    ("number", "number"),
    ("operator", ""),
    ("property", "property"),
    ("punctuation", ""),
    ("string", "string"),
    ("string.special.key", "property"),
    ("type", "type"),
    ("variable", ""),
    ("variable.builtin", "property"),
];

/// Our additions to the Rust grammar's highlights query.
///
/// The bundled query marks a call to a capitalized name, such as `Ok(())`,
/// as a function, which wins over its `constructor` rule. A tuple struct or
/// enum variant reads better in the type colour, as editors show it.
const RUST_EXTRA_QUERY: &str = r#"
((call_expression function: (identifier) @constructor)
 (#match? @constructor "^[A-Z]"))
"#;

/// The highlight configuration of each language, by code block language.
static CONFIGS: LazyLock<HashMap<&'static str, HighlightConfiguration>> = LazyLock::new(|| {
    let grammars = [
        (
            "rust",
            tree_sitter_rust::LANGUAGE.into(),
            [tree_sitter_rust::HIGHLIGHTS_QUERY, RUST_EXTRA_QUERY].concat(),
        ),
        (
            "bash",
            tree_sitter_bash::LANGUAGE.into(),
            tree_sitter_bash::HIGHLIGHT_QUERY.to_string(),
        ),
        (
            "toml",
            tree_sitter_toml_ng::LANGUAGE.into(),
            tree_sitter_toml_ng::HIGHLIGHTS_QUERY.to_string(),
        ),
        (
            "json",
            tree_sitter_json::LANGUAGE.into(),
            tree_sitter_json::HIGHLIGHTS_QUERY.to_string(),
        ),
    ];
    let names: Vec<&str> = NAMES.iter().map(|(name, _)| *name).collect();
    grammars
        .into_iter()
        .map(|(lang, language, query)| {
            let mut config = HighlightConfiguration::new(language, lang, &query, "", "")
                .unwrap_or_else(|err| panic!("the {lang} highlights query parses: {err}"));
            config.configure(&names);
            (lang, config)
        })
        .collect()
});

/// Returns the grammar name and configuration for a code block's language,
/// such as `rust` or `sh`.
fn config(lang: &str) -> Option<(&'static str, &'static HighlightConfiguration)> {
    let lang = match lang {
        "sh" | "shell" | "console" | "bash" => "bash",
        other => other,
    };
    CONFIGS
        .get_key_value(lang)
        .map(|(name, config)| (*name, config))
}

/// Returns `code` (plain text) as highlighted HTML.
///
/// A language without a grammar, such as `text`, comes back escaped only.
pub(crate) fn highlight(code: &str, lang: &str) -> String {
    highlight_lines(code, lang).concat()
}

/// Returns the highlighted HTML of each line of `code`, with its newline.
///
/// Each token is one flat `<span>` of the innermost highlight, so any line
/// can be wrapped on its own.
fn highlight_lines(code: &str, lang: &str) -> Vec<String> {
    let plain = || code.split_inclusive('\n').map(escape).collect();
    let Some((grammar, config)) = config(lang) else {
        return plain();
    };
    let mut highlighter = Highlighter::new();
    let Ok(events) = highlighter.highlight(config, code.as_bytes(), None, None, |_| None) else {
        return plain();
    };
    let mut lines = vec![String::new()];
    let mut stack: Vec<&str> = Vec::new();
    for event in events {
        match event {
            Ok(HighlightEvent::HighlightStart(h)) => {
                let (name, class) = NAMES[h.0];
                // The bash query marks some of a command's `--flags` as
                // constants and not others, so they all stay plain.
                let plain_flag = grammar == "bash" && name == "constant";
                stack.push(if plain_flag { "" } else { class });
            }
            Ok(HighlightEvent::HighlightEnd) => {
                stack.pop();
            }
            Ok(HighlightEvent::Source { start, end }) => {
                let class = stack.last().copied().unwrap_or("");
                for piece in code[start..end].split_inclusive('\n') {
                    let line = lines.last_mut().expect("one line at least");
                    push_span(line, piece, class);
                    if piece.ends_with('\n') {
                        lines.push(String::new());
                    }
                }
            }
            // Only a broken grammar fails here: show the block plain.
            Err(_) => return plain(),
        }
    }
    if lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines
}

/// Appends `text` to `html`, in a span of the class `class` unless it is empty.
///
/// A trailing newline stays outside the span.
fn push_span(html: &mut String, text: &str, class: &str) {
    let (body, newline) = match text.strip_suffix('\n') {
        Some(body) => (body, "\n"),
        None => (text, ""),
    };
    if class.is_empty() || body.trim().is_empty() {
        html.push_str(&escape(body));
    } else {
        html.push_str(&format!(
            r#"<span class="sx-{class}">{}</span>"#,
            escape(body)
        ));
    }
    html.push_str(newline);
}

/// Returns `code` as the numbered rows of the front page's code window.
pub(crate) fn numbered_rows(code: &str, lang: &str) -> String {
    highlight_lines(code, lang)
        .iter()
        .enumerate()
        .map(|(i, line)| {
            format!(
                r#"<span class="code-line"><span class="line-number" aria-hidden="true">{:02}</span><span>{}</span></span>"#,
                i + 1,
                line.trim_end_matches('\n')
            )
        })
        .collect()
}

/// Escapes `text` for an HTML text node.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Reverses [`escape`] and the quote entities that mdBook writes.
fn unescape(html: &str) -> String {
    html.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

/// Highlights every `<code class="language-...">` block of a docs page.
///
/// mdBook wraps the lines that rustdoc hides (`# ` lines) in
/// `<span class="boring">`, which its script folds away. Those lines are
/// highlighted with the rest of the block and wrapped again, so the fold and
/// the copy button keep working.
pub(crate) fn docs_page(page: &str) -> String {
    let block =
        Regex::new(r#"(?s)(<code class="language-([\w+-]+)[^"]*">)(.*?)(</code>)"#).unwrap();
    block
        .replace_all(page, |c: &Captures<'_>| {
            format!("{}{}{}", &c[1], code_block(&c[3], &c[2]), &c[4])
        })
        .into_owned()
}

/// Highlights the inner HTML of one code block, keeping its boring lines.
fn code_block(inner: &str, lang: &str) -> String {
    const OPEN: &str = r#"<span class="boring">"#;
    // Splits the block into plain text and the lines inside boring spans.
    let mut code = String::new();
    let mut boring = Vec::new();
    let mut rest = inner;
    while let Some(start) = rest.find(OPEN) {
        let Some(len) = rest[start..].find("</span>") else {
            break;
        };
        code.push_str(&unescape(&rest[..start]));
        let from = code.len();
        code.push_str(&unescape(&rest[start + OPEN.len()..start + len]));
        boring.push(from..code.len());
        rest = &rest[start + len + "</span>".len()..];
    }
    code.push_str(&unescape(rest));
    if boring.is_empty() {
        return highlight(&code, lang);
    }
    let starts = code.split_inclusive('\n').scan(0, |at, line| {
        let start = *at;
        *at += line.len();
        Some(start)
    });
    let mut out = String::new();
    let mut open = false;
    for (start, line) in starts.zip(highlight_lines(&code, lang)) {
        let hidden = boring.iter().any(|range| range.contains(&start));
        if hidden != open {
            out.push_str(if hidden { OPEN } else { "</span>" });
            open = hidden;
        }
        out.push_str(&line);
    }
    if open {
        out.push_str("</span>");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlights_rust_tokens() {
        let html = highlight("fn main() -> Result<()> { println!(\"hi\"); }\n", "rust");
        for class in ["keyword", "function", "type", "macro", "string"] {
            assert!(html.contains(&format!("sx-{class}")), "no {class}: {html}");
        }
    }

    #[test]
    fn highlights_a_variant_call_as_a_type() {
        let html = highlight("Ok(())\n", "rust");
        assert!(
            html.contains(r#"<span class="sx-type">Ok</span>"#),
            "{html}"
        );
    }

    #[test]
    fn highlights_calls_by_path_and_by_method() {
        let html = highlight("let n = Node::new(endpoint.clone());\n", "rust");
        assert!(
            html.contains(r#"<span class="sx-type">Node</span>"#),
            "{html}"
        );
        assert!(
            html.contains(r#"<span class="sx-function">new</span>"#),
            "{html}"
        );
        assert!(
            html.contains(r#"<span class="sx-function">clone</span>"#),
            "{html}"
        );
    }

    #[test]
    fn leaves_text_plain() {
        assert_eq!(highlight("a < b\n", "text"), "a &lt; b\n");
    }

    #[test]
    fn highlights_toml() {
        let html = highlight("[dependencies]\ntokio = { version = \"1\" }\n", "toml");
        assert!(html.contains("sx-type"), "{html}");
        assert!(html.contains("sx-string"), "{html}");
    }

    #[test]
    fn keeps_boring_lines() {
        let inner =
            "<span class=\"boring\">use a::B;\n</span>let b = B;\n<span class=\"boring\">}</span>";
        let html = code_block(inner, "rust");
        assert!(html.starts_with("<span class=\"boring\">"), "{html}");
        assert_eq!(html.matches("<span class=\"boring\">").count(), 2, "{html}");
        let text = Regex::new("<[^>]*>").unwrap().replace_all(&html, "");
        assert_eq!(text, "use a::B;\nlet b = B;\n}");
    }
}

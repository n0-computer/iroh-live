//! Syntax highlighting at build time, with syntect.
//!
//! Every code block of the docs and the front page goes through
//! [`highlight`]. syntect parses it into scopes, such as
//! `entity.name.function.rust`, and [`token_class`] maps each token's scopes
//! to one class, such as `sx-function`. `theme/site.css` gives those classes
//! the code colours of each theme, so no highlighter runs in the browser.

use std::sync::LazyLock;

use regex::{Captures, Regex};
use syntect::{
    parsing::{ParseState, ScopeStack, SyntaxDefinition, SyntaxReference, SyntaxSet},
    util::LinesWithEndings,
};

/// syntect's default syntaxes, with TOML added.
static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(|| {
    let mut builder = SyntaxSet::load_defaults_newlines().into_builder();
    let toml = SyntaxDefinition::load_from_str(
        include_str!("../syntaxes/TOML.sublime-syntax"),
        true,
        None,
    )
    .expect("the bundled TOML syntax parses");
    builder.add(toml);
    builder.build()
});

/// Maps scope prefixes to token classes.
///
/// The innermost scope that matches a prefix wins, and the first matching
/// prefix in this list.
const TOKEN_CLASSES: &[(&str, &str)] = &[
    ("comment", "comment"),
    ("punctuation.definition.comment", "comment"),
    ("string", "string"),
    ("punctuation.definition.string", "string"),
    ("constant.other.placeholder", "macro"),
    ("constant.character.escape", "macro"),
    ("constant.numeric", "number"),
    ("constant.language", "number"),
    ("variable.parameter.option", "number"),
    ("keyword.operator", ""),
    ("keyword", "keyword"),
    ("storage.modifier.lifetime", "lifetime"),
    ("storage", "keyword"),
    ("support.macro", "macro"),
    ("meta.annotation", "macro"),
    ("entity.name.function", "function"),
    ("support.function", "function"),
    ("variable.function", "function"),
    ("entity.name", "type"),
    ("support.type", "type"),
    ("variable.language", "lifetime"),
    ("variable.other.member", "lifetime"),
    ("variable.other.key", "lifetime"),
];

/// Returns the token class for a scope stack, or `""` for plain text.
fn token_class(stack: &ScopeStack) -> &'static str {
    for scope in stack.as_slice().iter().rev() {
        let name = scope.build_string();
        let found = TOKEN_CLASSES.iter().find(|(prefix, _)| {
            name.strip_prefix(prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        });
        if let Some((_, class)) = found {
            return class;
        }
    }
    ""
}

/// Returns the syntax for a code block's language, such as `rust` or `sh`.
fn syntax(lang: &str) -> Option<&'static SyntaxReference> {
    let token = match lang {
        "sh" | "shell" | "console" => "bash",
        "html" | "hbs" => "html",
        other => other,
    };
    SYNTAXES.find_syntax_by_token(token)
}

/// Returns `code` (plain text) as highlighted HTML.
///
/// A language without a syntax, such as `text`, comes back escaped only.
pub(crate) fn highlight(code: &str, lang: &str) -> String {
    highlight_lines(code, lang).concat()
}

/// Returns the highlighted HTML of each line of `code`, with its newline.
///
/// Each token is one flat `<span>`, so any line can be wrapped on its own.
fn highlight_lines(code: &str, lang: &str) -> Vec<String> {
    let plain = || LinesWithEndings::from(code).map(escape).collect();
    let Some(syntax) = syntax(lang) else {
        return plain();
    };
    let mut state = ParseState::new(syntax);
    let mut stack = ScopeStack::new();
    let mut out = Vec::new();
    for line in LinesWithEndings::from(code) {
        // Only a broken grammar fails here: show the block plain.
        let Ok(ops) = state.parse_line(line, &SYNTAXES) else {
            return plain();
        };
        let mut html = String::new();
        let mut at = 0;
        for (index, op) in &ops {
            push_token(&mut html, &line[at..*index], token_class(&stack), lang);
            at = *index;
            if stack.apply(op).is_err() {
                return plain();
            }
        }
        push_token(&mut html, &line[at..], token_class(&stack), lang);
        out.push(html);
    }
    out
}

/// Appends one token of the token class `class` to `html`.
///
/// In Rust, a plain word with a capital is a type name, which the grammar
/// leaves unscoped in paths and generics.
fn push_token(html: &mut String, text: &str, class: &str, lang: &str) {
    if text.is_empty() {
        return;
    }
    static TYPE_NAME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\b[A-Z][A-Za-z0-9_]*\b").unwrap());
    if class.is_empty() && lang == "rust" {
        let mut last = 0;
        for m in TYPE_NAME.find_iter(text) {
            html.push_str(&escape(&text[last..m.start()]));
            push_span(html, m.as_str(), "type");
            last = m.end();
        }
        html.push_str(&escape(&text[last..]));
    } else if class.is_empty() {
        html.push_str(&escape(text));
    } else {
        push_span(html, text, class);
    }
}

/// Appends `text` in a span of the token class `class`.
///
/// A trailing newline stays outside the span.
fn push_span(html: &mut String, text: &str, class: &str) {
    let (body, newline) = match text.strip_suffix('\n') {
        Some(body) => (body, "\n"),
        None => (text, ""),
    };
    if !body.is_empty() {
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
    let starts = LinesWithEndings::from(&code).scan(0, |at, line| {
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

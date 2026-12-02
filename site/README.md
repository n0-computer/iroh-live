# Site

This directory builds the iroh-live site: the front page, the docs from the
Markdown in [`docs/`](../docs), and the API docs. The pages stay the single
source and read the same on GitHub; nothing here changes them.

```text
site/
  book.toml                 mdBook configuration, with `src = "../docs"`
  theme/index.hbs           the docs page: header, sidebar, page, "On this page", pagination
  theme/header.hbs          the site header with its tabs, on every page
  theme/site.css            fonts, colour and size tokens, header styles: shared by all pages
  theme/iroh-live.css       the docs theme: palette, layout, sidebar, code, tables, callouts
  theme/iroh-live.js        the theme toggle, the search dialog, the current heading
  theme/head.hbs            sets the theme before the page renders
  theme/favicon.svg         the favicon; the header draws the logo inline
  theme/og-image.png        the image of link previews (1200x630)
  landing/index.html        the front page, ported from the iroh.live site
  landing/assets/           its CSS, script, fonts and platform logos
  api-index.html            the index of the API docs, copied to build/api/
  vercel.json               clean URLs on Vercel, copied to build/
  vercel/                   the deploy job's pinned Vercel CLI, updated by Dependabot
  tool/                     the `site` tool: build, serve, checks, mdBook preprocessor
```

## Build and serve

The tools are [mdBook](https://rust-lang.github.io/mdBook/) 0.5 and the Rust
toolchain. The API docs also need the system libraries and `npm` of a full
build (see [Install](../docs/getting-started/install.md)):

```sh
cargo install --locked mdbook@0.5.2
cargo make site               # build into site/build and check it
cargo make site-no-api        # the same without the API docs, in seconds
cargo make site-serve         # build without the API docs, serve on http://127.0.0.1:3000/
cargo make docs-check         # every docs check, see docs/internals/contributing.md
```

The tasks run the `site` binary of [`tool/`](tool):

```sh
cargo run -p iroh-live-site -- build [--no-api] [--preview] [--base PATH] [--serve [PORT]]
cargo run -p iroh-live-site -- serve [--port 3000] [--base /] [--dir site/build]
cargo run -p iroh-live-site -- check           # the Markdown links and the hand-written reference
cargo run -p iroh-live-site -- check-html      # the built site, also run by build
```

`build` writes the whole site to `site/build/`: the front page at the root,
the docs in `docs/` and the API docs in `api/`. It ends with `check-html`,
which fails on a broken link or anchor, on an internal link that still ends
in `.html`, and on the word "book" in visible text.

The base path is the URL path the site is served under. Vercel serves
production and every preview at `/`, so only a build hosted below a path,
such as `/docs-test/`, needs it. `--base` or the `SITE_BASE` variable sets
it, and the default is `/`. Every link on the site is relative, so only the
404 pages and `site-url` in mdBook use it. `serve` takes the same `--base`
and serves the site below it.

`--site-url` or `SITE_URL` (default `https://iroh.live/`) is the production
root URL. Canonical links, link previews and `sitemap.xml` use it.
`--preview` or `SITE_PREVIEW=1` marks a preview build, as for a pull
request: every page gets `noindex` and `robots.txt` disallows all. A build
with `--no-api` points its links into `api/` at `SITE_URL`, so a preview
without API docs has no broken links.

While editing pages, `mdbook serve site` serves the docs alone with live
reload. It runs the preprocessor through `cargo run`. It has no clean URLs,
no front page and no `site.css`, so the header and fonts are unstyled. Use
`cargo make site-serve` to see a page as it ships.

`theme/site.css` is the one set of design tokens: the light and dark
palette (on `data-theme` of `<html>`), the fonts, the radii and the header
height. `build` copies it to `build/assets/site.css`, and the front page,
the docs template and `api-index.html` link it before their own styles.

## Metadata

Every page gets a canonical link, a description, and Open Graph and Twitter
tags with `og-image.png`. A docs page's description is its first paragraph,
shortened to about 160 characters. A page can set its own with an HTML
comment, which GitHub does not show: `<!-- description: ... -->`.
`sitemap.xml` lists the front page and the docs pages by clean URL, without
the API docs, and `robots.txt` points at it.

## Clean URLs

After mdBook, `build` rewrites every internal link in the docs, the front
page and `api/index.html` to drop `.html`: `guides/publish.html` becomes
`guides/publish`, and `index.html` becomes its directory. It does the same in
the sidebar script and in the search index, and patches the sidebar script
so that it still marks the current page. rustdoc's own pages keep their
links. Vercel serves `guides/publish.html` at `/guides/publish` with
`cleanUrls` in [`vercel.json`](vercel.json), and so does `site serve`.

## API docs

The API docs are two `cargo doc --no-deps` runs: first the moq git
dependencies that the library API names, then the library crates of the
workspace with `--all-features`. The library crates are the published
members of the workspace. rustdoc links to a sibling crate's local
pages only if they exist when it starts, so the order matters. Types from
crates.io link to docs.rs through cargo's unstable `-Zrustdoc-map`,
which `build` turns on with `RUSTC_BOOTSTRAP=1` for these commands only.
`SITE_CARGO` replaces the `cargo`
command, for a wrapper that limits concurrent builds. rustdoc writes no index
page for a workspace, so `api-index.html` is that page.

The [site workflow](../.github/workflows/site.yml) builds the site and
deploys it to Vercel: `main` with the API docs to production, and each pull
request as a preview built with `SITE_PREVIEW=1 build --no-api`. The
[CI workflow](../.github/workflows/ci.yml) runs the docs checks once per pull
request: in its Linux job when code changes, otherwise in its Docs job with
`cargo make docs-check` when Markdown or `docs/` changes.

## Why mdBook with a theme

The docs were already laid out for mdBook (`SUMMARY.md`, relative `.md`
links), so mdBook reads them unchanged. The alternatives cost more than they
add:

- **Zola** needs front matter on every page and its own section layout, so
  the Markdown would stop being plain pages that GitHub renders.
- **Astro Starlight** looks good out of the box, but it brings a Node
  toolchain, a `package.json` with a few hundred transitive dependencies to
  keep updated, and its own content conventions.

mdBook is one Rust binary with built-in search, a light and dark theme
and edit links. The theme replaces mdBook's page
template with `theme/index.hbs`, which keeps the element ids that mdBook's
scripts look up (the sidebar, the search, a hidden theme list and menu bar),
so `book.js`, `toc.js` and the search work unchanged. Merge it with mdBook's
`index.hbs` when you upgrade mdBook (`mdbook init --theme` writes the stock
copy). The template renders the header, the sidebar and the titled previous
and next links. mdBook gives a template no section or heading data, so
`site build` fills the rest from `SUMMARY.md` and the rendered page: the
current tab, the breadcrumb, the section above the title, "On this page",
and the language label of each code block.

`site build` also highlights every code block, in the docs and on the front
page, with [tree-sitter](https://tree-sitter.github.io/) and the highlights
queries that the Rust, Bash, TOML and JSON grammar crates bundle
(`tool/src/highlight.rs`). Each token gets one class, such as `sx-function`,
which `theme/site.css` colours with One Dark or One Light. mdBook's
highlight.js is replaced by a stub in `theme/index.hbs`. The grammars are C,
so building the tool needs a C compiler.

The header is `theme/header.hbs`. mdBook renders it into the docs, and
`site build` puts it into `landing/index.html` and `api-index.html` in place
of their `<!-- site-header -->` marker, without the parts between
`<!-- docs-only -->` comments. The tabs link to a section's directory, or to
its first chapter in `SUMMARY.md` when it has no index page. A docs page
under `guides/` or `reference/` marks that tab, any other docs page marks
Docs.

Callouts are GitHub alerts, which mdBook 0.5 renders and GitHub shows too:
`> [!NOTE]`, `> [!TIP]`, `> [!WARNING]` and `> [!CAUTION]`. A plain
blockquote is a quote.

The front page is plain HTML, CSS and a small script, ported from the
iroh.live Dioxus site, and shares the theme choice with the docs through
the `mdbook-theme` key in local storage. Its code window comes from the
docs: the CLI tab from
[`docs/front-page.md`](../docs/front-page.md), whose commands the doc
command tests check, and the Rust tabs from the Rust quickstart, which
`iroh-live-doc-tests` compiles. `build` fills each
`<!-- snippet: PAGE N [LANG] -->` marker with the N-th block in LANG
(default `rust`) of that page.

## Links that leave the docs

Some pages link to examples or crate directories with relative paths such as
`../../iroh-live/examples/moq_only.rs`, which work on GitHub but point
nowhere on the site. The preprocessor (`site preprocess`) rewrites those,
and links to Markdown files that are not chapters (such as `SUMMARY.md`), to
GitHub URLs on `main`. A page links to the API docs by their published URL,
such as `https://iroh.live/api/iroh_live/`, so the link also works on
GitHub. The preprocessor turns those URLs into relative
links, which `check-html` checks like any other link. It skips them when the
site was built with `--no-api`.

# Site

This directory builds the iroh-live site: the front page, the docs from the
Markdown in [`docs/`](../docs), and the API docs. The pages stay the single
source and read the same on GitHub; nothing here changes them.

```text
site/
  book.toml                 mdBook configuration, with `src = "../docs"`
  theme/iroh-live.css       the docs theme: palette, layout, sidebar, code, tables, callouts
  theme/iroh-live.js        the site header, breadcrumb, "On this page", pagination, footer
  theme/head.hbs            sets the theme before the page renders
  theme/fonts/fonts.css     Space Grotesk and IBM Plex Mono (in landing/assets/fonts/) for the docs
  theme/favicon.svg         the logo, also the favicon
  landing/index.html        the front page, ported from the iroh.live site
  landing/assets/           its CSS, script and platform logos
  landing/snippets.py       fills the front page's code window from the library quickstart
  api-index.html            the index of the API docs, copied to build/api/
  preprocessors/repo-links.py   points links that leave docs/ at GitHub
  build.sh                  builds build/: the front page, build/docs/ and build/api/
  check-links.py            checks the links between built pages
```

## Build and serve

The tools are [mdBook](https://rust-lang.github.io/mdBook/) 0.5, the `python3`
that every Linux and macOS machine has, and for the API docs the Rust
toolchain with the system libraries and `npm` that a full build needs (see
[Install](../docs/getting-started/install.md)):

```sh
cargo install --locked mdbook@0.5.2
cargo make site               # build into site/build and check links
cargo make site-no-api        # the same without the API docs, in seconds
cargo make site-serve         # build and serve on http://127.0.0.1:3000/
```

`site/build.sh [--no-api] [--serve [PORT]]` does the same without
cargo-make. The front page is at `/`, the docs at `/docs/` and the API docs
at `/api/`. The API docs are `cargo doc --workspace --all-features --no-deps`
over the library crates, without the CLI and the demos. rustdoc writes no
index page for a workspace, so `api-index.html` is that page. While editing pages,
`mdbook serve site` serves the docs alone with live reload, without the
header's logo and the front page.

The [Docs site workflow](../.github/workflows/docs-site.yml) builds the site
and deploys it to GitHub Pages. It runs only when started by hand from the
Actions tab, and Pages has to be set to deploy from GitHub Actions.

## Why mdBook with a theme

The docs were already laid out for mdBook (`SUMMARY.md`, relative `.md`
links), so mdBook reads them unchanged. The alternatives cost more than they
add:

- **Zola** needs front matter on every page and its own section layout, so
  the Markdown would stop being plain pages that GitHub renders.
- **Astro Starlight** looks good out of the box, but it brings a Node
  toolchain, a `package.json` with a few hundred transitive dependencies to
  keep updated, and its own content conventions.

mdBook is one Rust binary with built-in search, a light and dark theme,
syntax highlighting and edit links. The theme keeps mdBook's stock
templates, so an mdBook upgrade does not need a template merge: the CSS
restyles mdBook's markup, and `theme/iroh-live.js` adds the site header and
the docs layout at load time, hiding mdBook's menu bar and arrows. If an
upgrade renames a CSS variable, a class or an element id, the fix is in
those two files. The header is written three times, in
`landing/index.html`, `api-index.html` and `theme/iroh-live.js`; change them
together.

Callouts are GitHub alerts, which mdBook 0.5 renders and GitHub shows too:
`> [!NOTE]`, `> [!WARNING]` and `> [!CAUTION]` (the docs design's Note,
Warning and Danger). A plain blockquote is a quote.

The front page is plain HTML, CSS and a small script, ported from the
iroh.live Dioxus site, and shares the theme choice with the docs through
the `mdbook-theme` key in local storage. Its Rust programs are the two in
the library quickstart, which the guide doctests compile; `build.sh` copies
them in with `landing/snippets.py`.

No page uses mermaid, so the ASCII diagrams stay as they are.

## Links to the API docs

A page links to the API docs by their published URL, such as
`https://n0-computer.github.io/iroh-live/api/iroh_live/`, so the link also
works on GitHub. The `repo-links` preprocessor turns those URLs into relative
links in the built docs, and `check-links.py` checks them like any other
link. It skips them when the site was built with `--no-api`.

## Links that leave the docs

Some pages link to examples or crate directories with relative paths such as
`../../iroh-live/examples/moq_only.rs`, which work on GitHub but point
nowhere on the site. The `repo-links` preprocessor rewrites those, and links
to Markdown files that are not chapters (such as `SUMMARY.md`), to GitHub
URLs on `main`.

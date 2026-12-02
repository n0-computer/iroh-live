#!/usr/bin/env python3
"""Fills the front page's code window with the compiled programs.

Replaces each `<!-- snippet: PAGE N -->` marker in the given HTML file with
the N-th (1-based) Rust code block of `docs/PAGE`, HTML-escaped, and writes
the result to stdout. The guide doctests compile those blocks (see
`iroh-live/src/lib.rs`), so the front page shows code that builds. Lines that
rustdoc hides (`# ...`) are left out, as on the docs page.

Usage: snippets.py landing/index.html > build/index.html
"""

import html
import os
import re
import sys

DOCS = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "docs")
MARKER = re.compile(r"<!-- snippet: (\S+) (\d+) -->")
BLOCK = re.compile(r"^```rust[^\n]*\n(.*?)^```", re.MULTILINE | re.DOTALL)


def snippet(page, number):
    with open(os.path.join(DOCS, page), encoding="utf-8") as f:
        blocks = BLOCK.findall(f.read())
    if not 1 <= number <= len(blocks):
        sys.exit(f"snippets.py: {page} has {len(blocks)} Rust blocks, not {number}")
    lines = [
        line for line in blocks[number - 1].splitlines()
        if line.strip() != "#" and not line.lstrip().startswith("# ")
    ]
    return html.escape("\n".join(lines), quote=False)


def main():
    with open(sys.argv[1], encoding="utf-8") as f:
        text = f.read()
    sys.stdout.write(MARKER.sub(lambda m: snippet(m.group(1), int(m.group(2))), text))


if __name__ == "__main__":
    main()

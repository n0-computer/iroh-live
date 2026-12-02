#!/usr/bin/env bash
# Writes two outputs to $GITHUB_OUTPUT:
#
# - `code`: false when a pull request changes only Markdown, the site or the
#   plans. ci.yml then skips its full jobs and runs only its `docs` job.
# - `docs`: true when a pull request changes a Markdown file. The Rust and
#   `irl` samples in the Markdown compile and run only then.
#
# Any other event, and a pull request whose file list cannot be read in full,
# sets both to true.
#
# Environment: GH_TOKEN (pull-requests: read), GITHUB_REPOSITORY, EVENT (the
# event name) and PR (the pull request number).
#
# No crate includes a Markdown file in its code or its rustdoc, so a Markdown
# file anywhere counts as docs. The CLI tests read docs/ and the
# iroh-live-doc-tests crate reads docs/ and the READMEs, and ci.yml's `docs`
# job runs both.
set -euo pipefail

out="${GITHUB_OUTPUT:-/dev/stdout}"

# A docs-only path: a Markdown file, a file under docs/, site/ or plans/, or a
# site workflow. The site tool in site/tool/ is a Rust crate of the workspace
# and counts as code.
docs_only() {
    case "$1" in
        *.md) return 0 ;;
        site/tool/*) return 1 ;;
        docs/* | site/* | plans/*) return 0 ;;
        .github/workflows/site.yml | .github/workflows/site-deploy.yml) return 0 ;;
        .github/workflows/site-vercel.yml | .github/scripts/site-pages.sh) return 0 ;;
    esac
    return 1
}

# A path that the samples read: a Markdown file, or a file under docs/.
samples_input() {
    case "$1" in
        *.md | docs/*) return 0 ;;
    esac
    return 1
}

if [[ "${EVENT:-}" != pull_request ]]; then
    echo "event ${EVENT:-unknown}: full CI"
    printf 'code=true\ndocs=true\n' >> "$out"
    exit 0
fi

# The API lists at most 3000 files of a pull request.
count="$(gh api "repos/$GITHUB_REPOSITORY/pulls/$PR" --jq .changed_files)"
if (( count >= 3000 )); then
    echo "$count changed files, more than the API lists: full CI"
    printf 'code=true\ndocs=true\n' >> "$out"
    exit 0
fi

files="$(gh api --paginate "repos/$GITHUB_REPOSITORY/pulls/$PR/files?per_page=100" \
    --jq '.[] | .filename, (.previous_filename // empty)')"
code=false
docs=false
while IFS= read -r file; do
    [[ -n "$file" ]] || continue
    if [[ "$code" == false ]] && ! docs_only "$file"; then
        echo "code change: $file"
        code=true
    fi
    if [[ "$docs" == false ]] && samples_input "$file"; then
        echo "docs change: $file"
        docs=true
    fi
done <<< "$files"

echo "code=$code docs=$docs"
printf 'code=%s\ndocs=%s\n' "$code" "$docs" >> "$out"

#!/usr/bin/env bash
# Writes `code=true` or `code=false` to $GITHUB_OUTPUT: false when a pull
# request changes only the docs, the site or the plans, which site.yml checks
# on its own. Any other event, and a pull request whose file list cannot be
# read in full, counts as a code change.
#
# Environment: GH_TOKEN (pull-requests: read), GITHUB_REPOSITORY, EVENT (the
# event name) and PR (the pull request number).
#
# Crate READMEs count as code: they are crate docs, so a change to one can
# break `cargo doc -D warnings`.
set -euo pipefail

out="${GITHUB_OUTPUT:-/dev/stdout}"

# A docs-only path: under docs/, site/ or plans/, a Markdown file at the
# root, or a site workflow. The site tool in site/tool/ is a Rust crate of
# the workspace and counts as code.
docs_only() {
    case "$1" in
        site/tool/*) return 1 ;;
        docs/* | site/* | plans/*) return 0 ;;
        */*) ;;
        *.md) return 0 ;;
    esac
    case "$1" in
        .github/workflows/site.yml | .github/workflows/site-deploy.yml) return 0 ;;
        .github/workflows/site-vercel.yml | .github/scripts/site-pages.sh) return 0 ;;
    esac
    return 1
}

if [[ "${EVENT:-}" != pull_request ]]; then
    echo "event ${EVENT:-unknown}: full CI"
    echo "code=true" >> "$out"
    exit 0
fi

# The API lists at most 3000 files of a pull request.
count="$(gh api "repos/$GITHUB_REPOSITORY/pulls/$PR" --jq .changed_files)"
if (( count >= 3000 )); then
    echo "$count changed files, more than the API lists: full CI"
    echo "code=true" >> "$out"
    exit 0
fi

files="$(gh api --paginate "repos/$GITHUB_REPOSITORY/pulls/$PR/files?per_page=100" \
    --jq '.[] | .filename, (.previous_filename // empty)')"
while IFS= read -r file; do
    [[ -n "$file" ]] || continue
    if ! docs_only "$file"; then
        echo "code change: $file"
        echo "code=true" >> "$out"
        exit 0
    fi
done <<< "$files"

echo "only docs, site or plans changed: full CI skipped, site.yml checks them"
echo "code=false" >> "$out"

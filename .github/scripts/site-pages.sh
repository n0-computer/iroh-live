#!/usr/bin/env bash
# Assembles the GitHub Pages tree from the site artifacts that site.yml
# uploads, and keeps the preview comment on each pull request current.
#
# Usage:
#   site-pages.sh assemble <out> <list>  production at <out>/, each open
#                                        pull request's preview at
#                                        <out>/preview/pr<N>/; writes one
#                                        "<N> <sha>" line per preview to <list>
#   site-pages.sh comment <pr> <body> [--existing]
#                                        create or update the preview comment;
#                                        with --existing, only update one
#
# Environment: GH_TOKEN (actions: read, and pull-requests: write for
# `comment`) and GITHUB_REPOSITORY.
#
# A Pages deploy replaces the whole site, so every deploy reassembles every
# part. This script only downloads and unpacks artifacts. It never runs
# anything from them.
set -euo pipefail

marker="<!-- site-preview -->"
repo="${GITHUB_REPOSITORY:-}"

die() { echo "::error::$*" >&2; exit 1; }

# latest <name> <branch>: prints "<artifact id> <head sha>" of the newest
# unexpired artifact <name> that a run on <branch> of this repository
# uploaded. A run from a fork runs the fork's copy of site.yml and could
# upload under any name, so the branch and the head repository both have to
# match.
latest() {
    local name=$1 branch=$2 all
    all="$(gh api --paginate "repos/$repo/actions/artifacts?name=$name&per_page=100" \
        --jq ".artifacts[]
            | select(.expired | not)
            | select(.workflow_run.head_branch == \"$branch\"
                and .workflow_run.head_repository_id == .workflow_run.repository_id)
            | \"\(.id) \(.workflow_run.head_sha)\"")"
    # The API lists the newest artifact first.
    printf '%s\n' "$all" | sed -n 1p
}

# unpack <artifact id> <dir>
unpack() {
    local id=$1 dir=$2 zip
    zip="$(mktemp --suffix .zip)"
    gh api "repos/$repo/actions/artifacts/$id/zip" > "$zip"
    mkdir -p "$dir"
    unzip -q "$zip" -d "$dir"
    rm -f "$zip"
}

assemble() {
    local out=$1 list=$2 found id sha
    mkdir -p "$out"
    : > "$list"

    found="$(latest site-main main)"
    [[ -n "$found" ]] || die "no unexpired site-main artifact; push to main or run site.yml on main"
    read -r id sha <<< "$found"
    echo "production: artifact $id from $sha"
    unpack "$id" "$out"
    rm -rf "$out/preview"

    # Open pull requests from branches of this repository. Fork pull requests
    # get no preview.
    local prs number branch
    prs="$(gh pr list --repo "$repo" --state open --limit 500 \
        --json number,headRefName,isCrossRepository \
        --jq '.[] | select(.isCrossRepository | not) | "\(.number) \(.headRefName)"')"
    while read -r number branch; do
        [[ -n "$number" ]] || continue
        found="$(latest "site-pr-$number" "$branch")"
        if [[ -z "$found" ]]; then
            # No build yet, the build failed, or the artifact expired.
            echo "#$number: no preview artifact, skipped"
            continue
        fi
        read -r id sha <<< "$found"
        echo "#$number: artifact $id from $sha"
        unpack "$id" "$out/preview/pr$number"
        echo "$number $sha" >> "$list"
    done <<< "$prs"
}

# comment <pr> <body>: edits the comment that carries the marker, or creates
# it, so a pull request has one preview comment however often it deploys. An
# unchanged body is not written again. With --existing it never creates one.
comment() {
    local pr=$1 body="$marker"$'\n'"$2" existing=${3:-} found id old
    found="$(gh api --paginate "repos/$repo/issues/$pr/comments" \
        --jq ".[] | select(.user.login == \"github-actions[bot]\"
            and (.body | startswith(\"$marker\"))) | .id")"
    id="$(printf '%s\n' "$found" | sed -n 1p)"
    if [[ -z "$id" ]]; then
        [[ "$existing" == --existing ]] && return
        gh api --method POST "repos/$repo/issues/$pr/comments" -f body="$body" >/dev/null
        return
    fi
    old="$(gh api "repos/$repo/issues/comments/$id" --jq .body)"
    if [[ "$old" != "$body" ]]; then
        gh api --method PATCH "repos/$repo/issues/comments/$id" -f body="$body" >/dev/null
    fi
}

[[ -n "${GH_TOKEN:-}" ]] || die "GH_TOKEN is not set"
[[ -n "$repo" ]] || die "GITHUB_REPOSITORY is not set"

case "${1:-}" in
    assemble)
        [[ $# -eq 3 ]] || die "usage: $0 assemble <out> <list>"
        assemble "$2" "$3"
        ;;
    comment)
        [[ ($# -eq 3 || "${4:-}" == --existing) && "$2" =~ ^[0-9]+$ ]] \
            || die "usage: $0 comment <pr> <body> [--existing]"
        comment "$2" "$3" "${4:-}"
        ;;
    *)
        die "usage: $0 assemble|comment ..."
        ;;
esac

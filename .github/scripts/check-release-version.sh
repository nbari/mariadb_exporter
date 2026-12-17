#!/usr/bin/env bash
set -euo pipefail

version=${1:?Expected a stable X.Y.Z version}
stable='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'
[[ "$version" =~ $stable ]] || { echo "::error::Invalid release version $version." >&2; exit 1; }
tags="$(gh api --paginate "repos/$GITHUB_REPOSITORY/tags?per_page=100" --jq '.[].name')"
latest="$(awk '/^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$/' <<<"$tags" | LC_ALL=C sort -V | tail -n 1)"
[[ -n "$latest" ]] || exit 0

# The release claims its tag before publishing, so a retry of the same run finds its own
# version already tagged; that is allowed only at the commit being released.
if [[ "$latest" == "$version" ]]; then
    tag_sha="$(gh api "repos/$GITHUB_REPOSITORY/git/ref/tags/$version" --jq '.object | select(.type == "commit").sha')"
    if [[ -n "${GITHUB_SHA:-}" && "$tag_sha" == "$GITHUB_SHA" ]]; then
        echo "tagged"
        exit 0
    fi
    echo "::error::$version is already tagged at $tag_sha." >&2
    exit 1
fi

IFS=. read -r major minor patch <<<"$latest"
next_patch="$major.$minor.$((patch + 1))"
next_minor="$major.$((minor + 1)).0"
next_major="$((major + 1)).0.0"
if [[ "$version" != "$next_patch" && "$version" != "$next_minor" && "$version" != "$next_major" ]]; then
    echo "::error::After $latest, the next release must be $next_patch, $next_minor, or $next_major (got $version)." >&2
    exit 1
fi

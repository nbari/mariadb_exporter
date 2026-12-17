#!/usr/bin/env bash
set -euo pipefail

releases="repos/$GITHUB_REPOSITORY/releases"
marker="<!-- Release run $GITHUB_RUN_ID at $GITHUB_SHA -->"

fail() { echo "::error::$*"; exit 1; }

find_release() {
    gh api --paginate --slurp "$releases?per_page=100" |
        jq -c --arg version "$VERSION" '
            [.[][] | select(.tag_name == $version)] |
            if length <= 1 then .[0] else error("Multiple releases for this version") end
        '
}

owned_release() {
    jq -e --arg sha "$GITHUB_SHA" --arg marker "$marker" '
        (.draft == false or .target_commitish == $sha) and ((.body // "") | contains($marker))
    ' <<<"$1" >/dev/null
}

verify_draft_assets() {
    local expected actual
    expected="$(cd dist && sha256sum -- * | awk '{print $2, "sha256:" $1}' | LC_ALL=C sort)"
    actual="$(jq -er '
        .assets[] |
        if .state == "uploaded" and (.digest | type == "string")
        then [.name, .digest] | join(" ")
        else error("Incomplete draft asset") end
    ' <<<"$1" | LC_ALL=C sort)"
    [[ "$actual" == "$expected" ]] || fail "The uploaded draft assets differ from the verified build."
}

# Pins the tag to the checked commit before the release is published. Creating a ref is
# create-only, so a tag someone else made in the meantime is never moved; it must already
# point here, as it does when an earlier attempt of this run claimed it. Publishing then
# finds the tag in place: GitHub ignores target_commitish once the tag exists.
claim_tag() {
    if gh api -X POST "repos/$GITHUB_REPOSITORY/git/refs" \
        -f "ref=refs/tags/$VERSION" -f "sha=$GITHUB_SHA" >/dev/null 2>&1; then
        echo "Tagged $VERSION at $GITHUB_SHA."
        return
    fi
    local claimed
    claimed="$(gh api "repos/$GITHUB_REPOSITORY/git/ref/tags/$VERSION" \
        --jq '.object | select(.type == "commit").sha')" ||
        fail "Could not create or read tag $VERSION."
    [[ "$claimed" == "$GITHUB_SHA" ]] ||
        fail "Tag $VERSION already points at $claimed instead of $GITHUB_SHA."
    echo "Tag $VERSION already points at $GITHUB_SHA."
}

local_sums="$(cd dist && sha256sum -- *)"
crate_sum="$(sha256sum -- "dist/$PACKAGE-$VERSION.crate" | cut -d ' ' -f 1)"
existing="$(find_release)"
if [[ "$existing" != null ]]; then
    owned_release "$existing" ||
        fail "Another run owns the release for $VERSION. Inspect $(jq -r .html_url <<<"$existing")."
fi
if [[ "$existing" == null ]] || jq -e '.draft == true' <<<"$existing" >/dev/null; then
    tag_status="$(bash .github/scripts/check-release-version.sh "$VERSION")"
    if [[ "$tag_status" == tagged ]]; then
        # Keep the draft and its run marker if publication failed after claiming the tag.
        [[ "$existing" != null ]] || fail "Tag $VERSION already exists without a draft owned by this run."
        draft="$existing"
    else
        if [[ "$existing" != null ]]; then
            gh api -X DELETE "$releases/$(jq -er .id <<<"$existing")"
        fi

        printf '\n%s\n' "$marker" >>"$RUNNER_TEMP/notes.md"
        gh release create "$VERSION" dist/* --draft --target "$GITHUB_SHA" \
            --title "$VERSION" --notes-file "$RUNNER_TEMP/notes.md"
        draft="$(find_release)"
        if ! jq -e '.draft == true' <<<"$draft" >/dev/null || ! owned_release "$draft"; then
            fail "The draft changed during upload."
        fi
    fi
    verify_draft_assets "$draft"

    held="$(bash .github/scripts/crates-io-checksum.sh "$PACKAGE" "$VERSION")"
    [[ "$held" == absent || "$held" == "$crate_sum" ]] ||
        fail "crates.io already holds $PACKAGE $VERSION with different bytes. Reconcile the package or choose another allowed version."
    bash .github/scripts/check-release-version.sh "$VERSION"
    claim_tag
    gh api -X PATCH "$releases/$(jq -er .id <<<"$draft")" -F draft=false -f make_latest=true >/dev/null
else
    echo "Verifying the already published release $VERSION."
fi

tag_sha="$(gh api "repos/$GITHUB_REPOSITORY/git/ref/tags/$VERSION" --jq '.object | select(.type == "commit").sha')"
[[ "$tag_sha" == "$GITHUB_SHA" ]] || fail "Tag $VERSION points at $tag_sha instead of $GITHUB_SHA."
published="$(mktemp -d)"
trap 'rm -rf -- "$published"' EXIT
gh release download "$VERSION" --dir "$published"
published_sums="$(cd "$published" && sha256sum -- *)"
[[ "$published_sums" == "$local_sums" ]] || fail "The published assets differ from the verified build."
echo "Verified release $VERSION at $GITHUB_SHA."
echo "crate_checksum=$crate_sum" >>"$GITHUB_OUTPUT"

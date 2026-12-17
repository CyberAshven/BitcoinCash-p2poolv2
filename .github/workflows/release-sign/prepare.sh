#!/usr/bin/env bash
# Fetch, check and stage the release set for signing. Read-only against GitHub.
# Env: EVENT TAG HEAD_SHA REPO WORK GITHUB_OUTPUT GH_TOKEN
# Writes ready=true|false (and dir=<path> when ready) to $GITHUB_OUTPUT.
# Exits 1 on a refuse, a checksum mismatch or a failed GitHub API call.
set -euo pipefail
shopt -s inherit_errexit

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
. "$here/lib.sh"

: "${EVENT:?}" "${TAG:?}" "${REPO:?}" "${WORK:?}" "${GITHUB_OUTPUT:?}"
HEAD_SHA="${HEAD_SHA:-}"

not_ready() {
  echo "ready=false" >>"$GITHUB_OUTPUT"
  exit 0
}

# Event and tag checks first, so a hostile tag name never reaches gh.
pre=$(decide "$EVENT" "$TAG" x x yes yes yes)
case "$pre" in
  skip*) echo "$pre" >&2; not_ready ;;
  refuse*) echo "$pre" >&2; exit 1 ;;
esac

# Look the tag up under refs/tags only, so a branch with the same name is
# never picked, and peel an annotated tag to its commit.
resolve_tag() {
  local obj type sha _
  obj=$(gh api "repos/$REPO/git/ref/tags/$TAG") || return 1
  for _ in 1 2 3 4 5; do
    type=$(jq -r '.object.type' <<<"$obj") || return 1
    sha=$(jq -r '.object.sha' <<<"$obj") || return 1
    [[ "$sha" =~ ^[0-9a-f]{40}$ ]] || return 1
    case "$type" in
      commit) echo "$sha"; return 0 ;;
      tag) obj=$(gh api "repos/$REPO/git/tags/$sha") || return 1 ;;
      *) return 1 ;;
    esac
  done
  return 1
}
if ! TAG_SHA=$(resolve_tag); then
  echo "could not resolve $TAG to a commit" >&2
  exit 1
fi
if [ "$EVENT" = workflow_dispatch ] && [ -z "$HEAD_SHA" ]; then
  HEAD_SHA="$TAG_SHA"
fi
if [ -z "$HEAD_SHA" ]; then
  echo "empty HEAD_SHA for event $EVENT" >&2
  exit 1
fi

status=$(gh api "repos/$REPO/compare/$TAG_SHA...main" -q .status)
case "$status" in
  ahead | identical) ancestor=yes ;;
  *) ancestor=no ;;
esac

rm -rf "$WORK/runs" "$WORK/assets" "$WORK/prev" "$WORK/sign" "$WORK/src"
mkdir -p "$WORK/runs" "$WORK/assets" "$WORK/prev" "$WORK/sign" "$WORK/src"

# Saves the newest successful push run of workflow $1 for TAG at TAG_SHA to
# $2, empty when there is none. Returns 1 when the API call or its answer
# fails, so a GitHub outage turns the job red instead of a green "wait".
save_run() {
  local runs
  runs=$(gh api "repos/$REPO/actions/workflows/$1/runs?head_sha=$TAG_SHA&event=push&status=success") || return 1
  newest_tag_run "$TAG" "$TAG_SHA" <<<"$runs" >"$2" || return 1
}
if ! save_run release.yml "$WORK/runs/release.json"; then
  echo "could not list Release runs" >&2
  exit 1
fi
if ! save_run release-windows.yml "$WORK/runs/release-windows.json"; then
  echo "could not list Release Windows runs" >&2
  exit 1
fi
release_ok=no windows_ok=no
if [ -s "$WORK/runs/release.json" ]; then release_ok=yes; fi
if [ -s "$WORK/runs/release-windows.json" ]; then windows_ok=yes; fi

decision=$(decide "$EVENT" "$TAG" "$HEAD_SHA" "$TAG_SHA" "$ancestor" "$release_ok" "$windows_ok")
echo "$decision" >&2
case "$decision" in
  skip* | wait*) not_ready ;;
  refuse*) exit 1 ;;
  sign) ;;
  *) echo "unexpected decision: $decision" >&2; exit 1 ;;
esac

gh release download "$TAG" -R "$REPO" -D "$WORK/assets"
# Read the release object after the download: an asset replaced before or
# during the download then shows a later updated_at, and one deleted after
# it shows up as unlisted.
gh api "repos/$REPO/releases/tags/$TAG" >"$WORK/release-api.json"
for f in "$WORK"/assets/SHA256SUMS.txt* "$WORK/assets/release.json"; do
  [ -e "$f" ] && mv "$f" "$WORK/prev/"
done

missing=$(missing_assets "$WORK/assets/dist-manifest.json" "$WORK/assets")
if [ -n "$missing" ]; then
  echo "wait missing assets: $(echo "$missing" | tr '\n' ' ')" >&2
  not_ready
fi
count=$(expected_assets "$WORK/assets/dist-manifest.json" | wc -l)
if [ "$count" -lt 3 ]; then
  echo "wait manifest lists too few assets ($count)" >&2
  not_ready
fi

# Sign only bytes that CI built at TAG_SHA: anyone with contents: write could
# otherwise replace an archive and its .sha256 and get them signed.
if ! assets_built_by_ci "$WORK/release-api.json" "$WORK/runs/release.json" "$WORK/runs/release-windows.json"; then
  echo "refuse a release asset was not uploaded by CI at $TAG_SHA" >&2
  exit 1
fi
if ! unlisted=$(unlisted_assets "$WORK/release-api.json" "$WORK/assets"); then
  echo "could not read the release asset list" >&2
  exit 1
fi
if [ -n "$unlisted" ]; then
  echo "refuse downloaded assets the release no longer lists: $(echo "$unlisted" | tr '\n' ' ')" >&2
  exit 1
fi

raw() {
  gh api -H 'Accept: application/vnd.github.raw' "repos/$REPO/contents/$1?ref=$TAG_SHA"
}
raw p2poolv2_lib/src/store/mod.rs >"$WORK/src/mod.rs"
if ! raw .github/release/min-pickaxe.txt >"$WORK/src/min-pickaxe.txt" 2>"$WORK/src/min.err"; then
  if grep -q -e '404' -e 'Not Found' "$WORK/src/min.err"; then
    rm -f "$WORK/src/min-pickaxe.txt"
  else
    cat "$WORK/src/min.err" >&2
    exit 1
  fi
fi

store=$(parse_store_format "$WORK/src/mod.rs")
min=$(read_min_pickaxe "$WORK/src/min-pickaxe.txt")
release_json "$TAG" "$store" "$min" >"$WORK/assets/release.json"

if ! build_sums "$WORK/assets" >"$WORK/sums.tmp"; then
  echo "refuse checksum check failed" >&2
  exit 1
fi
mv "$WORK/sums.tmp" "$WORK/sign/SHA256SUMS.txt"
cp "$WORK/assets/release.json" "$WORK/sign/release.json"

if already_signed "$WORK/sign" "$WORK/prev"; then
  echo "already signed" >&2
  not_ready
fi

{
  echo "ready=true"
  echo "dir=$WORK/sign"
} >>"$GITHUB_OUTPUT"

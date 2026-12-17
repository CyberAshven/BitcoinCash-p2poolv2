#!/usr/bin/env bash
# Pure decision and metadata functions for release-sign.yml.
# Sourced, never executed. Each prints to stdout; on error returns non-zero
# with the message on stderr.

valid_tag() {
  [[ "${1:-}" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]]
}

parse_store_format() {
  local file="$1" count
  count=$(grep -cE '^pub const STORE_FORMAT_VERSION: u32 = [0-9]+;$' "$file") || true
  if [ "$count" != 1 ]; then
    echo "expected exactly one STORE_FORMAT_VERSION line in $file, found $count" >&2
    return 1
  fi
  grep -E '^pub const STORE_FORMAT_VERSION: u32 = [0-9]+;$' "$file" | sed -E 's/.*= ([0-9]+);$/\1/'
}

read_min_pickaxe() {
  local file="$1" line
  if [ ! -f "$file" ]; then
    echo null
    return 0
  fi
  line=$(head -n 1 "$file")
  if [ "$line" = none ]; then
    echo null
  elif [[ "$line" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    printf '"%s"\n' "$line"
  else
    echo "bad min-pickaxe value in $file: $line" >&2
    return 1
  fi
}

release_json() {
  jq -cn --arg tag "$1" --argjson store "$2" --argjson min "$3" \
    '{tag: $tag, store_format: $store, min_pickaxe: $min}'
}

decide() {
  local event="$1" tag="$2" head_sha="$3" tag_sha="$4" ancestor="$5" release_ok="$6" windows_ok="$7"
  if [ "$event" != push ] && [ "$event" != workflow_dispatch ]; then
    echo "skip not a tag push"
  elif ! valid_tag "$tag"; then
    echo "refuse bad tag"
  elif [ "$head_sha" != "$tag_sha" ]; then
    echo "skip tag moved"
  elif [ "$ancestor" != yes ]; then
    echo "refuse not on main"
  elif [ "$release_ok" != yes ]; then
    echo "wait Release"
  elif [ "$windows_ok" != yes ]; then
    echo "wait Release Windows"
  else
    echo sign
  fi
}

expected_assets() {
  local manifest="$1"
  {
    jq -r '.releases[] | select(.app_name=="p2poolv2_node") | .artifacts[]' "$manifest" |
      grep -v -e '\.sha256$' -e '^sha256\.sum$'
    echo p2poolv2_node-x86_64-pc-windows-msvc.zip
    echo dist-manifest.json
  } | LC_ALL=C sort -u
}

missing_assets() {
  local manifest="$1" dir="$2" name
  if [ ! -f "$manifest" ]; then
    echo dist-manifest.json
    return 0
  fi
  expected_assets "$manifest" | while IFS= read -r name; do
    [ -e "$dir/$name" ] || echo "$name"
  done
}

build_sums() {
  local dir="$1" name want got
  while IFS= read -r name; do
    got=$(sha256sum "$dir/$name" | cut -c1-64)
    # Callers run this under `if !`, where set -e is off, so check the hash.
    if ! [[ "$got" =~ ^[0-9a-f]{64}$ ]]; then
      echo "could not hash $name" >&2
      return 1
    fi
    if [ -f "$dir/$name.sha256" ]; then
      want=$(awk 'NR==1{print $1}' "$dir/$name.sha256" | tr 'A-F' 'a-f')
      if ! [[ "$want" =~ ^[0-9a-f]{64}$ ]]; then
        echo "malformed .sha256 file for $name" >&2
        return 1
      fi
      if [ "$want" != "$got" ]; then
        echo "checksum mismatch for $name" >&2
        return 1
      fi
    fi
    printf '%s  %s\n' "$got" "$name"
  done < <(find "$dir" -maxdepth 1 -type f -printf '%f\n' |
    grep -v -e '\.sha256$' -e '^sha256\.sum$' -e '^SHA256SUMS\.txt$' -e '^SHA256SUMS\.txt\.sigstore\.json$' |
    LC_ALL=C sort)
}

already_signed() {
  local new="$1" prev="$2"
  [ -f "$prev/SHA256SUMS.txt" ] && [ -f "$prev/SHA256SUMS.txt.sigstore.json" ] && [ -f "$prev/release.json" ] &&
    [ -f "$new/SHA256SUMS.txt" ] && [ -f "$new/release.json" ] &&
    cmp -s "$new/SHA256SUMS.txt" "$prev/SHA256SUMS.txt" &&
    cmp -s "$new/release.json" "$prev/release.json"
}

# newest_tag_run TAG SHA < RUNS_LIST: prints the newest successful push run
# for TAG at SHA from a workflow runs list, or nothing when there is none.
# Fails when the answer is not one runs list.
newest_tag_run() {
  jq -cn --arg tag "$1" --arg sha "$2" '
    input
    | if (.workflow_runs | type) != "array" then error("not a workflow runs list") else . end
    | [.workflow_runs[]
       | select(.head_branch == $tag and .head_sha == $sha and .event == "push" and .conclusion == "success")]
    | sort_by(.created_at, .id) | last // empty'
}

# assets_built_by_ci RELEASE RELEASE_RUN WINDOWS_RUN: files holding the
# release object and the two run objects. Every asset except the signed set
# must be uploaded by github-actions[bot] (id 41898282) and last updated
# inside [created_at, updated_at] of the run that builds it: Release Windows
# for the Windows zip and its .sha256, Release for the rest. Otherwise
# returns 1 naming the first offending asset.
assets_built_by_ci() {
  local bad
  bad=$(jq -rn --argjson bot 41898282 --arg zip p2poolv2_node-x86_64-pc-windows-msvc.zip \
    --slurpfile rel "$1" --slurpfile run "$2" --slurpfile win "$3" '
    def window_ok: type == "object" and (.created_at | type) == "string" and (.updated_at | type) == "string";
    if ($rel[0].assets | type) != "array" then "the release has no assets list"
    else
      [$rel[0].assets[]
       | select(.name | IN("release.json", "SHA256SUMS.txt", "SHA256SUMS.txt.sigstore.json") | not)
       | (if .name == $zip or .name == $zip + ".sha256" then $win[0] else $run[0] end) as $r
       | if ($r | window_ok | not) then "\(.name): no successful run to check it against"
         elif .uploader.id != $bot then "\(.name): uploaded by \(.uploader.login // "unknown"), not github-actions[bot]"
         elif (.updated_at | type) != "string" or .updated_at < $r.created_at or .updated_at > $r.updated_at
         then "\(.name): updated \(.updated_at), outside \($r.name // "its run") \($r.created_at) to \($r.updated_at)"
         else empty end]
      | first // empty
    end') || { echo "could not read the release or run JSON" >&2; return 1; }
  if [ -n "$bad" ]; then
    echo "$bad" >&2
    return 1
  fi
}

# unlisted_assets RELEASE DIR: prints each file in DIR that the release
# object does not list, such as an asset deleted after the download.
unlisted_assets() {
  local names name
  names=$(jq -r '.assets[].name' "$1") || return 1
  while IFS= read -r name; do
    grep -qxF -- "$name" <<<"$names" || echo "$name"
  done < <(find "$2" -maxdepth 1 -type f -printf '%f\n' | LC_ALL=C sort)
}

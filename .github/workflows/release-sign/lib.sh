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

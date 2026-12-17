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

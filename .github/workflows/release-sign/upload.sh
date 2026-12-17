#!/usr/bin/env bash
# Upload the signed set to the release. Env: TAG REPO DIR GH_TOKEN
set -euo pipefail

: "${TAG:?}" "${REPO:?}" "${DIR:?}"

for f in release.json SHA256SUMS.txt SHA256SUMS.txt.sigstore.json; do
  if [ ! -f "$DIR/$f" ]; then
    echo "missing $DIR/$f" >&2
    exit 1
  fi
done

gh release upload "$TAG" -R "$REPO" --clobber \
  "$DIR/release.json" "$DIR/SHA256SUMS.txt" "$DIR/SHA256SUMS.txt.sigstore.json"

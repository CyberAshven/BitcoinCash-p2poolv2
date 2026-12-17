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

# One file per call, in this order, stopping at the first failure. The order
# matters: a run that dies part way leaves a missing bundle, or an old
# SHA256SUMS.txt or release.json that differs from what the next run builds,
# so already_signed is false and that run signs again. (An old file equal to
# the new one means that part did not change, and the set is complete.)
# Uploading the sums before the bundle could leave new sums beside the old
# bundle, which already_signed would accept on every later run.
for f in SHA256SUMS.txt.sigstore.json SHA256SUMS.txt release.json; do
  gh release upload "$TAG" -R "$REPO" --clobber "$DIR/$f"
done

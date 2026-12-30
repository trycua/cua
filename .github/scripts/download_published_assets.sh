#!/usr/bin/env bash
# Download the assets of a release that match any PATTERN (shell globs) to DIR.
#
#   .github/scripts/download_published_assets.sh TAG DIR PATTERN...
#
# For feeds and manifests a workflow reads, edits and publishes again. An asset
# (or release) that does not exist yet is normal, and nothing is written for
# it. Anything else fails: `gh release download ... || true` also hid network
# and API errors, and the step then republished as if nothing was there.
# Needs GH_TOKEN and GITHUB_REPOSITORY.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/retry.sh"
[ $# -ge 3 ] || { echo "usage: $0 TAG DIR PATTERN..." >&2; exit 2; }
tag="$1" dir="$2"; shift 2
names=""

list_assets() {
  if names="$(gh release view "$tag" --repo "$GITHUB_REPOSITORY" --json assets --jq '.assets[].name' 2>&1)"; then
    return 0
  fi
  if grep -qx 'release not found' <<<"$names"; then names=""; return 0; fi
  echo "$names" >&2
  return 1
}

retry list_assets || { echo "::error::cannot list the assets of $tag" >&2; exit 1; }
mkdir -p "$dir"
while IFS= read -r name; do
  for pattern in "$@"; do
    # shellcheck disable=SC2053 # $pattern is a glob on purpose
    [[ "$name" == $pattern ]] || continue
    retry gh release download "$tag" --pattern "$name" --dir "$dir" --clobber --repo "$GITHUB_REPOSITORY" ||
      { echo "::error::$name is on $tag but could not be downloaded" >&2; exit 1; }
    break
  done
done <<<"$names"

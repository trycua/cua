#!/usr/bin/env bash
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

# Prints the path of the cua-spacesd the app bundles in Contents/Helpers (its host service):
# $CUA_SPACESD_BIN when set, else the pinned release (libs/cua-spacesd/VERSION,
# the version cua-host downloads for CLI-only installs), downloaded once into
# .build/spacesd/<version>/.
#
#   scripts/fetch-spacesd.sh [arm64 x86_64]
#
# The download is never checked against the .sha256 beside it: whoever can
# replace a release asset can replace that too. Like the Cua Driver
# (fetch-cua-driver.sh), the binary must be Developer ID signed by Cua's team,
# with the hardened runtime, under cua-spacesd's own identifier; and it must
# report the pinned version, so an older signed release cannot stand in for it.
# Every run checks this, for a binary downloaded earlier too. No SHA-256 is
# committed: Release Please commits VERSION before that release is built and
# signed, so its hash cannot be known then.
#
# The release's macOS archives carry one universal binary; each requested
# architecture must be in it.
#
# For tests: CUA_SPACESD_RELEASE_BASE_URL (where the asset is, instead of the
# GitHub release download URL).
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
repo="$(cd "$here/../.." && pwd)"
archs="${*:-$(uname -m)}"
team=YCK386LBJ7
identifier=com.trycua.cua-env-driver # BUNDLE_ID in cd-cua-spacesd.yml

# Fails, saying why, unless `$1` is the cua-spacesd release `$2`, signed by Cua.
verify_release() {
  local bin="$1" version="$2" flags reported
  codesign --verify --strict -R="anchor apple generic and certificate leaf[subject.OU] = \"$team\" and identifier \"$identifier\"" "$bin" 2>/dev/null ||
    { echo "$bin is not cua-spacesd signed by Cua's Developer ID (team $team)" >&2; return 1; }
  flags="$(codesign -dv "$bin" 2>&1 | sed -n 's/^CodeDirectory.*flags=\([^ ]*\).*/\1/p')"
  case "$flags" in *runtime*) ;; *) echo "$bin is not signed with the hardened runtime ($flags)" >&2; return 1 ;; esac
  # Runs it, so only once the signature is known to be ours.
  reported="$("$bin" --version 2>/dev/null | awk 'NR == 1 {print $NF}')" || reported=""
  [ "$reported" = "$version" ] ||
    { echo "$bin reports version '$reported', libs/cua-spacesd/VERSION says $version" >&2; return 1; }
}

if [ -n "${CUA_SPACESD_BIN:-}" ]; then
  [ -x "$CUA_SPACESD_BIN" ] || { echo "CUA_SPACESD_BIN=$CUA_SPACESD_BIN is not an executable" >&2; exit 1; }
  bin="$CUA_SPACESD_BIN"
else
  version="$(tr -d '[:space:]' < "$repo/libs/cua-spacesd/VERSION")"
  release_repo="${CUA_RELEASE_REPOSITORY:-trycua/cua}"
  dir="$here/.build/spacesd/$version"
  bin="$dir/cua-spacesd"
  if [ -x "$bin" ]; then
    verify_release "$bin" "$version" || { echo "remove $bin to download it again" >&2; exit 1; }
  else
    base="${CUA_SPACESD_RELEASE_BASE_URL:-https://github.com/$release_repo/releases/download/cua-spacesd-v$version}"
    asset="cua-spacesd-macos-aarch64.tar.gz"
    tmp="$(mktemp -d)"
    trap 'rm -rf "$tmp"' EXIT
    curl -fsSL --retry 3 -o "$tmp/$asset" "$base/$asset"
    mkdir -p "$tmp/x"
    tar -xzf "$tmp/$asset" -C "$tmp/x" cua-spacesd ||
      { echo "cua-spacesd $version: $asset lacks cua-spacesd" >&2; exit 1; }
    chmod 0755 "$tmp/x/cua-spacesd"
    verify_release "$tmp/x/cua-spacesd" "$version" || exit 1
    mkdir -p "$dir"
    install -m 0755 "$tmp/x/cua-spacesd" "$bin"
  fi
fi
for arch in $archs; do
  lipo "$bin" -verify_arch "$arch" || { echo "$bin has no $arch slice ($(lipo -archs "$bin"))" >&2; exit 1; }
done
echo "$bin"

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
# with the hardened runtime, under cua-spacesd's own identifier, on every
# slice; and it must report the pinned version, so an older signed release
# cannot stand in for it. Every run checks this, for a binary downloaded
# earlier too. No SHA-256 is committed: Release Please commits VERSION before
# that release is built and signed, so its hash cannot be known then.
#
# The release's macOS archives carry one universal binary; each requested
# architecture must be in it.
#
# For tests: CUA_SPACESD_RELEASE_BASE_URL (where the asset is, instead of the
# GitHub release download URL; must start with https:// or file://).
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
repo="$(cd "$here/../.." && pwd)"
archs="${*:-$(uname -m)}"
team=YCK386LBJ7
identifier=com.trycua.cua-env-driver # BUNDLE_ID in cd-cua-spacesd.yml

# Fails, saying why, unless `$1` is the cua-spacesd release `$2`, signed by Cua.
verify_release() {
  local bin="$1" version="$2" present arch checked dv_out flags req reported
  req="anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[field.1.2.840.113635.100.6.1.13] and certificate leaf[subject.OU] = \"$team\" and identifier \"$identifier\""
  present="$(lipo -archs "$bin" 2>/dev/null)" && [ -n "$present" ] ||
    { echo "$bin is not a Mach-O binary" >&2; return 1; }
  for arch in $present; do
    codesign --verify --strict --arch="$arch" -R="$req" "$bin" 2>/dev/null ||
      { echo "$bin ($arch) is not cua-spacesd signed by Cua's Developer ID (team $team)" >&2; return 1; }
    if ! dv_out="$(codesign -dv --arch="$arch" "$bin" 2>&1)"; then
      echo "$bin ($arch) code signature could not be read" >&2
      return 1
    fi
    flags="$(printf '%s\n' "$dv_out" | sed -n 's/^CodeDirectory.*flags=\([^ ]*\).*/\1/p')"
    case "$flags" in *runtime*) ;; *) echo "$bin ($arch) is not signed with the hardened runtime ($flags)" >&2; return 1 ;; esac
  done
  checked=0
  for arch in $archs; do
    lipo "$bin" -verify_arch "$arch" 2>/dev/null ||
      { echo "$bin has no $arch slice ($present)" >&2; return 1; }
    checked=1
  done
  [ "$checked" = 1 ] || { echo "no architecture requested" >&2; return 1; }
  # Runs it, so only once every slice's signature is known to be ours.
  reported="$("$bin" --version 2>/dev/null | sed -n '1p')" || reported=""
  [ "$reported" = "cua-spacesd $version" ] ||
    { echo "$bin reports version '$reported', expected 'cua-spacesd $version' (libs/cua-spacesd/VERSION says $version)" >&2; return 1; }
}

if [ -n "${CUA_SPACESD_BIN:-}" ]; then
  [ -x "$CUA_SPACESD_BIN" ] || { echo "CUA_SPACESD_BIN=$CUA_SPACESD_BIN is not an executable" >&2; exit 1; }
  bin="$CUA_SPACESD_BIN"
  for arch in $archs; do
    lipo "$bin" -verify_arch "$arch" 2>/dev/null ||
      { echo "$bin has no $arch slice ($(lipo -archs "$bin" 2>/dev/null || echo "not a Mach-O binary"))" >&2; exit 1; }
  done
else
  version="$(tr -d '[:space:]' < "$repo/libs/cua-spacesd/VERSION")"
  [ -n "$version" ] || { echo "$repo/libs/cua-spacesd/VERSION is empty" >&2; exit 1; }
  release_repo="${CUA_RELEASE_REPOSITORY:-trycua/cua}"
  dir="$here/.build/spacesd/$version"
  bin="$dir/cua-spacesd"
  if [ -L "$bin" ]; then
    echo "$bin is a symlink; remove $bin to download it again" >&2
    exit 1
  elif [ -f "$bin" ] && [ ! -L "$bin" ] && [ -x "$bin" ]; then
    verify_release "$bin" "$version" || { echo "remove $bin to download it again" >&2; exit 1; }
  elif [ -e "$bin" ]; then
    echo "$bin is not a regular executable; remove $bin to download it again" >&2
    exit 1
  else
    if [ -n "${CUA_SPACESD_RELEASE_BASE_URL:-}" ]; then
      base="$CUA_SPACESD_RELEASE_BASE_URL"
      case "$base" in
        https://*) curl_proto=(--proto '=https' --proto-redir '=https' --tlsv1.2) ;;
        file://*) curl_proto=(--proto '=file' --proto-redir '=file') ;;
        *) echo "CUA_SPACESD_RELEASE_BASE_URL must start with https:// or file:// (got: $base)" >&2; exit 1 ;;
      esac
    else
      base="https://github.com/$release_repo/releases/download/cua-spacesd-v$version"
      curl_proto=(--proto '=https' --proto-redir '=https' --tlsv1.2)
    fi
    asset="cua-spacesd-macos-aarch64.tar.gz"
    tmp="$(mktemp -d)"
    stage=""
    cleanup() {
      if [ -n "${stage:-}" ]; then rm -f -- "$stage"; fi
      if [ -n "${tmp:-}" ]; then rm -rf -- "$tmp"; fi
    }
    trap cleanup EXIT
    curl -fsSL --retry 3 "${curl_proto[@]}" -o "$tmp/$asset" "$base/$asset"
    mkdir -p "$tmp/x"
    tar -xzf "$tmp/$asset" -C "$tmp/x" cua-spacesd ||
      { echo "cua-spacesd $version: $asset lacks cua-spacesd" >&2; exit 1; }
    [ -f "$tmp/x/cua-spacesd" ] && [ ! -L "$tmp/x/cua-spacesd" ] ||
      { echo "cua-spacesd $version: $asset cua-spacesd is not a regular file" >&2; exit 1; }
    chmod 0755 "$tmp/x/cua-spacesd"
    verify_release "$tmp/x/cua-spacesd" "$version" || exit 1
    mkdir -p "$dir"
    stage="$(mktemp "$dir/.cua-spacesd.XXXXXX")"
    cp "$tmp/x/cua-spacesd" "$stage"
    chmod 0755 "$stage"
    mv -f "$stage" "$bin"
    stage=""
  fi
fi
echo "$bin"

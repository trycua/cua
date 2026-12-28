#!/usr/bin/env bash
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.
#
# scripts/fetch-spacesd.sh refuses a cua-spacesd that Cua's team did not sign,
# even when the checksum beside it matches, one without the hardened runtime,
# one of another version, and a downloaded copy that was changed later. Runs a
# copy of the script in a temporary tree against a local archive: no network,
# no certificate (a codesign shim stands in for a good signature).
#
#   scripts/tests/fetch-spacesd-test.sh
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

app="$work/repo/apps/cua-spaces-macos"
mkdir -p "$app/scripts" "$work/repo/libs/cua-spacesd" "$work/src" "$work/srv" "$work/shims"
cp "$here/scripts/fetch-spacesd.sh" "$app/scripts/"
echo 9.9.9 >"$work/repo/libs/cua-spacesd/VERSION"
cached="$app/.build/spacesd/9.9.9/cua-spacesd"
asset=cua-spacesd-macos-aarch64.tar.gz

# The daemon stub: prints its version, and leaves a mark that it was run.
cat >"$work/stub.c" <<'STUB'
#include <stdio.h>
int main(void) {
  FILE *f = fopen(RAN, "w");
  if (f) fclose(f);
  puts("cua-spacesd " VERSION);
  return 0;
}
STUB
release() { # version: serve that release, with a matching checksum beside it
  cc -arch arm64 -arch x86_64 -DVERSION="\"$1\"" -DRAN="\"$work/ran\"" -o "$work/src/cua-spacesd" "$work/stub.c"
  codesign -s - -f -i com.trycua.cua-env-driver "$work/src/cua-spacesd" 2>/dev/null
  tar -czf "$work/srv/$asset" -C "$work/src" cua-spacesd
  (cd "$work/srv" && shasum -a 256 "$asset" >"$asset.sha256")
}
# codesign that accepts a signature only for the requirement the script must
# ask for, and shows the flags in SHIM_FLAGS.
cat >"$work/shims/codesign" <<'SHIM'
#!/bin/bash
case "$*" in
  "--verify --strict -R=anchor apple generic and certificate leaf[subject.OU] = \"YCK386LBJ7\" and identifier \"com.trycua.cua-env-driver\" "*)
    exit "${SHIM_VERIFY:-0}" ;;
  "-dv "*) echo "CodeDirectory v=20500 size=1 flags=${SHIM_FLAGS:-0x10000(runtime)} hashes=1" >&2 ;;
  *) echo "unexpected codesign $*" >&2; exit 1 ;;
esac
SHIM
chmod 0755 "$work/shims/codesign"

fetch() { env -u CUA_SPACESD_BIN CUA_SPACESD_RELEASE_BASE_URL="file://$work/srv" "$@" "$app/scripts/fetch-spacesd.sh" arm64 x86_64 2>&1; }
signed=(PATH="$work/shims:$PATH")
refuses() { # label expected-message [env...]
  local label="$1" want="$2" out
  shift 2
  if out="$(fetch "$@")"; then echo "FAIL: $label: accepted" >&2; exit 1; fi
  case "$out" in *"$want"*) echo "ok: refuses $label" ;; *) echo "FAIL: $label: wanted '$want', got: $out" >&2; exit 1 ;; esac
}
not_cached() { [ ! -e "$cached" ] || { echo "FAIL: a refused download was kept" >&2; exit 1; }; }

release 9.9.9
refuses "an ad hoc signed binary whose published checksum matches" "is not cua-spacesd signed by Cua's Developer ID (team YCK386LBJ7)"
not_cached
[ ! -e "$work/ran" ] || { echo "FAIL: a binary with no trusted signature was run" >&2; exit 1; }
echo "ok: and never runs it"

cp /bin/ls "$work/src/cua-spacesd"
tar -czf "$work/srv/$asset" -C "$work/src" cua-spacesd
refuses "a binary somebody else signed" "is not cua-spacesd signed by Cua's Developer ID"
not_cached

release 9.9.9
refuses "a signature without the hardened runtime" "not signed with the hardened runtime (0x0(none))" "${signed[@]}" "SHIM_FLAGS=0x0(none)"
not_cached

release 9.9.8
refuses "an older signed release under the pinned version" "reports version '9.9.8', libs/cua-spacesd/VERSION says 9.9.9" "${signed[@]}"
not_cached

tar -czf "$work/srv/$asset" -C "$work" stub.c
refuses "an archive without cua-spacesd" "lacks cua-spacesd" "${signed[@]}"
not_cached

release 9.9.9
rm "$work/srv/$asset.sha256"
out="$(fetch "${signed[@]}")"
if [ "$out" != "$cached" ] || ! cmp -s "$cached" "$work/src/cua-spacesd"; then echo "FAIL: pinned release: $out" >&2; exit 1; fi
echo "ok: accepts the pinned release, asking for no checksum file"

rm "$work/srv/$asset"
[ "$(fetch "${signed[@]}")" = "$cached" ] || { echo "FAIL: the downloaded copy was not reused" >&2; exit 1; }
echo "ok: reuses the downloaded copy"
refuses "a downloaded copy whose signature no longer verifies" "remove $cached to download it again" "${signed[@]}" SHIM_VERIFY=1

[ "$(fetch CUA_SPACESD_BIN="$work/src/cua-spacesd")" = "$work/src/cua-spacesd" ] || { echo "FAIL: CUA_SPACESD_BIN" >&2; exit 1; }
echo "ok: CUA_SPACESD_BIN names a build of your own"

team="$(plutil -extract teamId raw -o - "$here/cua-driver.release.json")"
grep -qx "team=$team" "$here/scripts/fetch-spacesd.sh" || { echo "FAIL: the team is not cua-driver.release.json's ($team)" >&2; exit 1; }
echo "ok: the team is the Cua Driver's ($team)"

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
  puts(PROG " " VERSION);
  return 0;
}
STUB
release() { # version [prog] [arch-flags...]: serve that release, with a matching checksum beside it
  local ver="$1" prog="${2:-cua-spacesd}"
  shift
  if [ "$#" -gt 0 ]; then shift; fi
  local arch_flags=(-arch arm64 -arch x86_64)
  if [ "$#" -gt 0 ]; then arch_flags=("$@"); fi
  cc "${arch_flags[@]}" -DPROG="\"$prog\"" -DVERSION="\"$ver\"" -DRAN="\"$work/ran\"" -o "$work/src/cua-spacesd" "$work/stub.c"
  codesign -s - -f -i com.trycua.cua-env-driver "$work/src/cua-spacesd" 2>/dev/null
  tar -czf "$work/srv/$asset" -C "$work/src" cua-spacesd
  (cd "$work/srv" && shasum -a 256 "$asset" >"$asset.sha256")
}
# codesign that accepts a signature only for the exact Developer ID requirement
# (including both Apple Developer ID OIDs) and per-arch invocation.
want_req='-R=anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[field.1.2.840.113635.100.6.1.13] and certificate leaf[subject.OU] = "YCK386LBJ7" and identifier "com.trycua.cua-env-driver"'
cat >"$work/shims/codesign" <<'SHIM'
#!/bin/bash
if [ -n "${SHIM_CODESIGN_LOG:-}" ]; then printf '%s\n' "$*" >>"$SHIM_CODESIGN_LOG"; fi
want='-R=anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[field.1.2.840.113635.100.6.1.13] and certificate leaf[subject.OU] = "YCK386LBJ7" and identifier "com.trycua.cua-env-driver"'
if [ "$#" -eq 5 ] && [ "$1" = --verify ] && [ "$2" = --strict ] && [ "${3#--arch=}" != "$3" ] && [ "$4" = "$want" ]; then
  arch="${3#--arch=}"
  if [ -n "${SHIM_VERIFY_FAIL_ARCH:-}" ] && [ "$arch" = "$SHIM_VERIFY_FAIL_ARCH" ]; then exit 1; fi
  exit "${SHIM_VERIFY:-0}"
elif [ "$#" -eq 3 ] && [ "$1" = -dv ] && [ "${2#--arch=}" != "$2" ]; then
  arch="${2#--arch=}"
  flags="${SHIM_FLAGS:-0x10000(runtime)}"
  if [ -n "${SHIM_FLAGS_FAIL_ARCH:-}" ] && [ "$arch" = "$SHIM_FLAGS_FAIL_ARCH" ]; then flags="0x0(none)"; fi
  echo "CodeDirectory v=20500 size=1 flags=$flags hashes=1" >&2
  exit 0
else
  echo "unexpected codesign $*" >&2
  exit 1
fi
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
not_cached() {
  [ ! -e "$cached" ] && [ ! -L "$cached" ] || { echo "FAIL: a refused download was kept" >&2; exit 1; }
  ! ls "$app/.build/spacesd/9.9.9"/.cua-spacesd.* >/dev/null 2>&1 || { echo "FAIL: staging file left behind" >&2; exit 1; }
}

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

refuses "a universal binary whose x86_64 slice fails signature verification" "is not cua-spacesd signed by Cua's Developer ID" "${signed[@]}" SHIM_VERIFY_FAIL_ARCH=x86_64
not_cached

refuses "a universal binary whose x86_64 slice lacks hardened runtime" "(x86_64) is not signed with the hardened runtime" "${signed[@]}" SHIM_FLAGS_FAIL_ARCH=x86_64
not_cached

if out="$(env -u CUA_SPACESD_BIN CUA_SPACESD_RELEASE_BASE_URL="file://$work/srv" "${signed[@]}" SHIM_VERIFY_FAIL_ARCH=x86_64 "$app/scripts/fetch-spacesd.sh" arm64 2>&1)"; then
  echo "FAIL: single-arch fetch accepted a universal binary with an invalid x86_64 slice" >&2
  exit 1
fi
not_cached
echo "ok: refuses a universal binary with an invalid unrequested slice before caching"

release 9.9.9 cua-spacesd -arch arm64
refuses "a binary missing a requested architecture before caching" "has no x86_64 slice" "${signed[@]}"
not_cached
[ ! -e "$work/ran" ] || { echo "FAIL: a binary missing a requested slice was run" >&2; exit 1; }
echo "ok: and does not run it"

release 9.9.8
refuses "an older signed release under the pinned version" "reports version 'cua-spacesd 9.9.8', expected 'cua-spacesd 9.9.9'" "${signed[@]}"
not_cached

release 9.9.9 other-tool
refuses "a binary reporting a different program name with the same version" "reports version 'other-tool 9.9.9', expected 'cua-spacesd 9.9.9'" "${signed[@]}"
not_cached

tar -czf "$work/srv/$asset" -C "$work" stub.c
refuses "an archive without cua-spacesd" "lacks cua-spacesd" "${signed[@]}"
not_cached

# Tarball symlink: rejected before chmod can dereference it.
mkdir -p "$work/sym"
printf 'secret\n' >"$work/sym-target"
chmod 0600 "$work/sym-target"
ln -s "$work/sym-target" "$work/sym/cua-spacesd"
tar -czf "$work/srv/$asset" -C "$work/sym" cua-spacesd
refuses "an archive whose cua-spacesd entry is a symlink" "cua-spacesd is not a regular file" "${signed[@]}"
not_cached
[ "$(stat -f %Lp "$work/sym-target")" = "600" ] || { echo "FAIL: symlink target permissions were changed" >&2; exit 1; }
echo "ok: and never chmods the symlink target"

# Scheme enforcement and curl TLS/protocol flags.
mkdir -p "$work/curl-shims"
cat >"$work/curl-shims/curl" <<'CURL'
#!/bin/bash
printf '%s\n' "$*" >>"$SHIM_CURL_LOG"
exit 42
CURL
chmod 0755 "$work/curl-shims/curl"
: >"$work/curl.log"
for bad_url in "http://example.invalid/release" "ftp://example.invalid/release"; do
  refuses "a non-HTTPS release base URL ($bad_url)" "must start with https:// or file://" \
    CUA_SPACESD_RELEASE_BASE_URL="$bad_url" PATH="$work/curl-shims:$PATH" SHIM_CURL_LOG="$work/curl.log"
done
[ ! -s "$work/curl.log" ] || { echo "FAIL: curl was called for a disallowed URL scheme" >&2; exit 1; }
echo "ok: never invokes curl for http:// or ftp://"

for url_case in "default" "https://example.invalid/release"; do
  : >"$work/curl.log"
  if [ "$url_case" = default ]; then
    env -u CUA_SPACESD_BIN -u CUA_SPACESD_RELEASE_BASE_URL PATH="$work/curl-shims:$PATH" SHIM_CURL_LOG="$work/curl.log" \
      "$app/scripts/fetch-spacesd.sh" arm64 >/dev/null 2>&1 || true
  else
    env -u CUA_SPACESD_BIN CUA_SPACESD_RELEASE_BASE_URL="$url_case" PATH="$work/curl-shims:$PATH" SHIM_CURL_LOG="$work/curl.log" \
      "$app/scripts/fetch-spacesd.sh" arm64 >/dev/null 2>&1 || true
  fi
  grep -F >/dev/null -- "--proto =https --proto-redir =https --tlsv1.2" "$work/curl.log" ||
    { echo "FAIL: $url_case did not pass strict HTTPS curl flags: $(cat "$work/curl.log")" >&2; exit 1; }
done
echo "ok: passes --proto =https --proto-redir =https --tlsv1.2 for HTTPS downloads"

# Empty VERSION file.
: >"$work/repo/libs/cua-spacesd/VERSION"
refuses "an empty VERSION file" "is empty" "${signed[@]}"
echo 9.9.9 >"$work/repo/libs/cua-spacesd/VERSION"

release 9.9.9
rm "$work/srv/$asset.sha256"
: >"$work/codesign.log"
out="$(fetch "${signed[@]}" SHIM_CODESIGN_LOG="$work/codesign.log")"
if [ "$out" != "$cached" ] || ! cmp -s "$cached" "$work/src/cua-spacesd"; then echo "FAIL: pinned release: $out" >&2; exit 1; fi
! ls "$app/.build/spacesd/9.9.9"/.cua-spacesd.* >/dev/null 2>&1 || { echo "FAIL: staging file left behind after install" >&2; exit 1; }
for arch in arm64 x86_64; do
  grep -F >/dev/null -- "--verify --strict --arch=$arch $want_req " "$work/codesign.log" ||
    { echo "FAIL: missing per-arch verify with both OIDs for $arch" >&2; exit 1; }
  grep -F >/dev/null -- "-dv --arch=$arch " "$work/codesign.log" ||
    { echo "FAIL: missing per-arch -dv for $arch" >&2; exit 1; }
done
if ! grep -F >/dev/null -- "1.2.840.113635.100.6.2.6" "$work/codesign.log" ||
  ! grep -F >/dev/null -- "1.2.840.113635.100.6.1.13" "$work/codesign.log"; then
  echo "FAIL: Developer ID OIDs missing from codesign -R" >&2
  exit 1
fi
echo "ok: accepts the pinned release, asking for no checksum file, verifying both OIDs on every slice"

rm "$work/srv/$asset"
[ "$(fetch "${signed[@]}")" = "$cached" ] || { echo "FAIL: the downloaded copy was not reused" >&2; exit 1; }
echo "ok: reuses the downloaded copy"
refuses "a downloaded copy whose signature no longer verifies" "remove $cached to download it again" "${signed[@]}" SHIM_VERIFY=1

# Cache-hit symlink guard (valid target and dangling).
rm "$cached"
ln -s "$work/src/cua-spacesd" "$cached"
refuses "a cached entry that is a symlink to a file" "is a symlink" "${signed[@]}"
rm "$cached"
ln -s "$work/does-not-exist" "$cached"
refuses "a cached entry that is a dangling symlink" "is a symlink" "${signed[@]}"
rm "$cached"

[ "$(fetch CUA_SPACESD_BIN="$work/src/cua-spacesd")" = "$work/src/cua-spacesd" ] || { echo "FAIL: CUA_SPACESD_BIN" >&2; exit 1; }
echo "ok: CUA_SPACESD_BIN names a build of your own"

team="$(plutil -extract teamId raw -o - "$here/cua-driver.release.json")"
grep -qx "team=$team" "$here/scripts/fetch-spacesd.sh" || { echo "FAIL: the team is not cua-driver.release.json's ($team)" >&2; exit 1; }
echo "ok: the team is the Cua Driver's ($team)"

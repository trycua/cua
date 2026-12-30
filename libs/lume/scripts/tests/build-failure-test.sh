#!/bin/bash
# SPDX-License-Identifier: MIT
# Runs the scripts of scripts/build in a copied tree that still has the binary
# of an earlier build, with stand-ins for swift and Apple's tools, and checks
# that a failed build or packaging step ends them. Nothing is built or signed.
set -euo pipefail

LUME_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
WORK=$(cd "$(mktemp -d)" && pwd -P)
trap 'rm -rf "$WORK"' EXIT
CASE=""

fail() {
  echo "FAIL: $CASE: $1" >&2
  [ ! -f "$ROOT/output" ] || cat "$ROOT/output" >&2
  exit 1
}

stub() {
  printf '#!/bin/bash\necho "$(basename "$0") $*" >> "$ROOT/calls"\n%s\n' "$2" > "$ROOT/bin/$1"
  chmod 755 "$ROOT/bin/$1"
}

start_case() {
  CASE="$1"
  ROOT="$WORK/${1// /-}"
  mkdir -p "$ROOT/bin" "$ROOT/home" "$ROOT/lume/scripts" "$ROOT/lume/resources" \
    "$ROOT/lume/.build/release" "$ROOT/lume/.build/debug"
  cp -R "$LUME_DIR/scripts/build" "$ROOT/lume/scripts/"
  cp "$LUME_DIR/resources/Info.plist" "$LUME_DIR/resources/AppIcon.icns" "$ROOT/lume/resources/"
  echo profile > "$ROOT/lume/resources/embedded.provisionprofile"
  echo old > "$ROOT/lume/.build/release/lume"
  echo old > "$ROOT/lume/.build/debug/lume"
  : > "$ROOT/calls"
  stub swift 'for config in debug release; do echo new > ".build/$config/lume"; done'
  stub codesign ''
  stub pkgbuild 'echo package > "${@: -1}"'
  stub xcrun 'echo "  id: 1234"; echo "  status: Accepted"'
}

# run SCRIPT [VAR=value...]
run() {
  local script="$1"
  shift
  env -i ROOT="$ROOT" HOME="$ROOT/home" TMPDIR="$ROOT" PATH="$ROOT/bin:/usr/bin:/bin:/usr/sbin:/sbin" \
    CERT_APPLICATION_NAME=app CERT_INSTALLER_NAME=installer APPLE_ID=id TEAM_ID=team \
    APP_SPECIFIC_PASSWORD=password VERSION=1.2.3 "$@" \
    "$ROOT/lume/scripts/build/$script" > "$ROOT/output" 2>&1
}

for script in build-debug.sh build-release.sh build-release-notarized.sh; do
  start_case "$script"
  run "$script" || fail "the build failed"
  grep -q '^codesign ' "$ROOT/calls" || fail "nothing was signed"

  start_case "$script failed build"
  stub swift 'exit 1'
  if run "$script"; then fail "it reports success although the build failed"; fi
  ! grep -q '^codesign ' "$ROOT/calls" || fail "the binary of an earlier build was signed"
done

start_case "notarized archive"
run build-release-notarized.sh || fail "the build failed"
archive="$ROOT/lume/.release/lume-1.2.3-darwin-$(uname -m).tar.gz"
[ "$(tar -xzOf "$archive" lume.app/Contents/MacOS/lume)" = new ] || fail "the archive has another binary"

start_case "failed signature"
stub codesign 'exit 1'
if run build-release-notarized.sh; then fail "it reports success"; fi
! grep -q '^pkgbuild ' "$ROOT/calls" || fail "an unsigned app was packaged"

# notarytool exits with an error, and its log is still fetched.
start_case "refused notarization"
stub xcrun 'case "$2" in submit) echo "  id: 1234"; echo "  status: Invalid"; exit 1 ;; esac'
if run build-release-notarized.sh LOG_LEVEL=minimal; then fail "it reports success"; fi
grep -q '^xcrun notarytool log 1234 ' "$ROOT/calls" || fail "the notarization log was not fetched"

echo "All build failure tests passed"

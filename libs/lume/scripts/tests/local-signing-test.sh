#!/bin/bash
# SPDX-License-Identifier: MIT
#
# Signing test for the scripts that build Lume from source: build-debug.sh,
# build-release.sh and install-local.sh --bridged-entitlement. The lume each one
# produces must launch and keep the entitlement that lets it start VMs.
#
# codesign is real. swift is a stub that "builds" a tiny C program, and HOME is a
# fake one, so Lume is not compiled and the real home is not touched. The program
# is not a copy of a system one such as /usr/bin/true: those are arm64e, which
# macOS 15 kills at launch once Apple's signature is gone. Lume is arm64.
#
# Usage: libs/lume/scripts/tests/local-signing-test.sh

set -euo pipefail

LUME_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
if [ "$(id -u)" -eq 0 ]; then
  echo "SKIP: install-local.sh refuses to run as root."
  exit 0
fi

WORK="$(mktemp -d "${TMPDIR:-/tmp}/lume-signing-test.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

fail() {
  echo "FAIL: $1" >&2
  exit 1
}

mkdir -p "$WORK/bin" "$WORK/home" "$WORK/lume"
cp -R "$LUME_DIR/scripts" "$LUME_DIR/resources" "$WORK/lume/"
echo 'int main(void) { return 0; }' > "$WORK/lume.c"
clang -o "$WORK/built-lume" "$WORK/lume.c" || fail "clang could not build the stand-in for lume"
cat > "$WORK/bin/swift" <<STUB
#!/bin/sh
config=debug
case "\$*" in *"-c release"*) config=release ;; esac
mkdir -p ".build/\$config"
cp "$WORK/built-lume" ".build/\$config/lume"
STUB
chmod +x "$WORK/bin/swift"

# check SCRIPT BINARY [OPTION...]: runs SCRIPT, then checks the BINARY it made.
check() {
  local script="$1" binary="$2"
  shift 2
  env -u SUDO_USER HOME="$WORK/home" PATH="$WORK/bin:$PATH" \
    /bin/bash "$WORK/lume/scripts/$script" "$@" > "$WORK/output" 2>&1 ||
    { cat "$WORK/output" >&2; fail "$script failed"; }
  "$binary" --version || fail "$script: macOS does not launch the signed lume"
  codesign -d --entitlements - "$binary" 2>/dev/null |
    grep -q 'com\.apple\.security\.virtualization' ||
    fail "$script: the signed lume may not start VMs"
}

check build/build-debug.sh "$WORK/lume/.build/debug/lume"
check build/build-release.sh "$WORK/home/.local/share/lume/lume.app/Contents/MacOS/lume"
# An ad-hoc signature cannot carry the bridged entitlement, so this ends in the
# standalone binary.
check install-local.sh "$WORK/home/.local/share/lume-local/lume-local" \
  --bridged-entitlement --no-background-service

echo "local signing tests passed"

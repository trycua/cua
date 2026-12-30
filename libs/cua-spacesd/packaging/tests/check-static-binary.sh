#!/usr/bin/env bash
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

# Hermetic test: packaging/release/check-static-binary.sh passes a static
# binary only when `readelf` said so. Fake `readelf` and `file` on PATH; the
# "binary" is a script that answers --version and supervise.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
gate="$here/../release/check-static-binary.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
fail=0

mkdir -p "$work/bin"
cat >"$work/spacesd" <<'FAKE'
#!/bin/sh
[ "$1" != supervise ] || exit 7
echo "cua-spacesd 0.0.0"
FAKE
cat >"$work/bin/readelf" <<'FAKE'
#!/usr/bin/env bash
case "$FAKE_ELF $1" in
  broken*) echo "readelf: error" >&2; exit 1 ;;
  "interp -l") echo "  INTERP 0x318" ;;
  "needed -d") echo " (NEEDED) Shared library: [libc.so.6]" ;;
esac
# More than a pipe holds: a reader that stops at its match fails the writer.
if [ "$FAKE_ELF" != static ]; then printf '  LOAD 0x%0100d\n' {1..5000}; fi
FAKE
printf '#!/bin/sh\necho "$1: ELF"\n' >"$work/bin/file"
chmod +x "$work/spacesd" "$work/bin/readelf" "$work/bin/file"

check() { # name fake-elf expected(pass|fail)
  if PATH="$work/bin:$PATH" FAKE_ELF="$2" bash "$gate" "$work/spacesd" >"$work/out" 2>&1; then
    got=pass
  else
    got=fail
  fi
  if [ "$got" = "$3" ]; then echo "ok   $1"; else
    echo "FAIL $1: $got"; sed 's/^/     | /' "$work/out"; fail=1
  fi
}

check "a static binary passes" static pass
check "a binary with an interpreter is refused" interp fail
check "a binary with needed libraries is refused" needed fail
check "a binary readelf cannot read is refused" broken fail
exit "$fail"

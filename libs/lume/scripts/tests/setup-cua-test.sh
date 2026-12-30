#!/bin/bash
# SPDX-License-Identifier: MIT
# Runs the steps of setup-cua.sh against a fake HOME, with stand-ins for sudo,
# git, curl and the commands that change the system. Nothing leaves the machine.
set -euo pipefail

SCRIPTS="$(cd "$(dirname "$0")/.." && pwd)"
WORK=$(cd "$(mktemp -d)" && pwd -P)
trap 'rm -rf "$WORK"' EXIT
CASE=""

fail() {
  echo "FAIL: $CASE: $1" >&2
  [ ! -f "$WORK/output" ] || cat "$WORK/output" >&2
  exit 1
}

stub() {
  printf '#!/bin/bash\n%s\n' "$2" > "$WORK/bin/$1"
  chmod 755 "$WORK/bin/$1"
}

mkdir "$WORK/bin" "$WORK/etc"
# Runs the command as this user, and asks for the password as sudo does.
stub sudo '[ "$1" != -A ] || { shift; "$SUDO_ASKPASS" >> "$WORK/passwords"; }
[ "$1" != -v ] || exit 0
[ "$1" != install ] || { shift; while [ $# -gt 0 ]; do case "$1" in -o|-g) shift 2 ;; *) set -- "$@" "$1"; shift ;; esac
  [ "${1:-}" != "$WORK/etc/kcpassword" ] || { set -- "${@:2}" "$1"; break; }; done; exec install "$@"; }
exec "$@"'
for name in defaults pmset brew chown wget unzip; do stub "$name" 'echo "$(basename "$0") $*" >> "$WORK/calls"'; done
stub git 'echo "git $*" >> "$WORK/calls"; case "$1" in init) mkdir -p "$3/.git" "$3/utils"; echo page > "$3/vnc.html" ;; esac'
stub curl 'out=/dev/stdout file=archive; while [ $# -gt 0 ]; do case "$1" in -o) out="$2" ;; *.sha256) file=archive.sha256 ;; esac; shift; done
cat "$WORK/$file" > "$out"'

# run NAME STEPS: runs shell code STEPS after everything setup-cua.sh defines.
# With ANSWERS it asks, and gets those lines; without, it runs with --yes.
ANSWERS=""
run() {
  local yes=--yes
  [ -z "$ANSWERS" ] || yes=""
  CASE="$1"
  rm -rf "$WORK/home" "$WORK/tmp" "$WORK/novnc"
  rm -f "$WORK/passwords" "$WORK/calls" "$WORK/etc/kcpassword"
  mkdir -p "$WORK/home/.cua-env/venv/bin" "$WORK/tmp"
  printf '#!/bin/bash\necho "pip $*" >> "$WORK/calls"\n' > "$WORK/home/.cua-env/venv/bin/pip"
  chmod 755 "$WORK/home/.cua-env/venv/bin/pip"
  {
    sed -n '1,/^# Main$/p' "$SCRIPTS/setup-cua.sh" | sed \
      -e "s|/etc/kcpassword|$WORK/etc/kcpassword|g" \
      -e "s|/tmp/kcpassword|$WORK/tmp/kcpassword|g" \
      -e "s|/usr/local/share/novnc|$WORK/novnc|g" \
      -e "s|cd /tmp|cd $WORK/tmp|" \
      -e "s|/opt/homebrew|$WORK/brew|g"
    echo "$2"
  } > "$WORK/script.sh"
  # umask 022: what the script creates is readable by others unless it says so.
  (umask 022; env -i WORK="$WORK" HOME="$WORK/home" TMPDIR="$WORK/tmp" PATH="$WORK/bin:$PATH" \
    VM_PASSWORD="$PASSWORD" /bin/bash "$WORK/script.sh" ${yes:+"$yes"} \
    > "$WORK/output" 2>&1 <<< "$ANSWERS")
}

decode() {
  python3 -c 'import sys
key = bytes.fromhex("7d895223d2bcddeaa3b91f")
data = open(sys.argv[1], "rb").read()
assert len(data) % 12 == 0, len(data)
plain = bytes(b ^ key[i % len(key)] for i, b in enumerate(data))
sys.stdout.buffer.write(plain[:plain.index(0)])' "$1"
}

for PASSWORD in lume 'twelve-chars' 'a"b$(touch "$WORK/ran")`touch "$WORK/ran"`\n'"'c" 'pässwörd-é'; do
  run "password $PASSWORD" 'setup_sudo; configure_system' || fail "the script failed"
  [ "$(sort -u "$WORK/passwords")" = "$PASSWORD" ] || fail "sudo got another password: $(sort -u "$WORK/passwords")"
  [ "$(decode "$WORK/etc/kcpassword")" = "$PASSWORD" ] || fail "auto-login got another password"
  [ "$(stat -f %Lp "$WORK/etc/kcpassword")" = 600 ] || fail "others can read the auto-login password"
  [ ! -e "$WORK/ran" ] || fail "the password ran as code"
  [ -z "$(ls -A "$WORK/tmp")" ] || fail "left behind: $(ls -A "$WORK/tmp")"
done

PASSWORD=lume
run "noVNC" setup_novnc || fail "the script failed"
grep -Eq '^git .* fetch .* [0-9a-f]{40}$' "$WORK/calls" || fail "noVNC is not fetched at a fixed commit"
[ "$(cat "$WORK/novnc/vnc.html")" = page ] || fail "noVNC is not installed"
[ ! -e "$WORK/novnc/.git" ] || fail "the git directory is served"
grep -Eq '^pip .*websockify==[0-9.]+$' "$WORK/calls" || fail "websockify is not pinned"

mkdir "$WORK/daemon"
echo daemon > "$WORK/daemon/cua-spacesd"
tar -czf "$WORK/archive" -C "$WORK/daemon" cua-spacesd
(cd "$WORK" && shasum -a 256 archive > archive.sha256)
run "published checksum" setup_spacesd || fail "the script failed"
[ "$(cat "$WORK/home/.cua-env/bin/cua-spacesd")" = daemon ] || fail "cua-spacesd is not installed"

echo "$(printf '0%.0s' {1..64})  archive" > "$WORK/archive.sha256"
if run "other checksum" setup_spacesd; then fail "the script went on"; fi
[ ! -e "$WORK/home/.cua-env/bin/cua-spacesd" ] || fail "an unverified cua-spacesd was installed"
: > "$WORK/archive.sha256"
if run "no checksum" setup_spacesd; then fail "the script went on"; fi
[ ! -e "$WORK/home/.cua-env/bin/cua-spacesd" ] || fail "an unverified cua-spacesd was installed"

# Python, packages, cua-spacesd and the LaunchAgent declined; noVNC and the
# system configuration accepted. A declined step ends only itself.
stub brew '[ "$1" != list ]'
stub sleep ''
ANSWERS=$'n\nn\nn\ny\nn\ny'
run "declined steps" "$(sed '1,/^# Main$/d' "$SCRIPTS/setup-cua.sh")" || fail "the script ended early"
[ ! -e "$WORK/home/.cua-env/bin/cua-spacesd" ] || fail "cua-spacesd was installed anyway"
[ ! -e "$WORK/home/Library/LaunchAgents/com.trycua.spacesd.plist" ] || fail "the LaunchAgent was created anyway"
[ -x "$WORK/home/.cua-env/start_websockify.sh" ] || fail "noVNC is not installed"
grep -Eq '^pip .*websockify==[0-9.]+$' "$WORK/calls" || fail "noVNC has no websockify"
[ "$(decode "$WORK/etc/kcpassword")" = lume ] || fail "the system is not configured"
grep -q 'Setup Complete' "$WORK/output" || fail "the script did not reach its end"

echo "setup-cua.sh tests passed"

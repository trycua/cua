#!/usr/bin/env bash
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

# Hermetic test: what packaging/install.sh does to the token file and the
# service on Linux. Fake `uname`, `id`, `systemctl` and `sudo` on PATH; the
# fake `sudo` runs the command with every system path moved into a temp dir.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
installer="$here/../install.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
fail=0

mkdir -p "$work/bin"
printf 'spacesd-binary\n' >"$work/spacesd"
cat >"$work/bin/uname" <<'FAKE'
#!/bin/sh
case "$1" in -m) echo x86_64 ;; *) echo Linux ;; esac
FAKE
cat >"$work/bin/id" <<'FAKE'
#!/bin/sh
echo 1000
FAKE
cat >"$work/bin/systemctl" <<'FAKE'
#!/bin/sh
echo "$*" >>"$FAKE_ROOT/systemctl.log"
FAKE
cat >"$work/bin/sudo" <<'FAKE'
#!/usr/bin/env bash
args=()
for a in "$@"; do
  for dir in /etc/cua /etc/systemd /usr/local/bin /var/lib/cua; do
    a="${a//"$dir"/$FAKE_ROOT$dir}"
  done
  args+=("$a")
done
exec "${args[@]}"
FAKE
chmod +x "$work/bin/uname" "$work/bin/id" "$work/bin/systemctl" "$work/bin/sudo"

new_root() { # name
  root="$work/$1"
  env_file="$root/etc/cua/spacesd.env"
  mkdir -p "$root/etc/cua" "$root/etc/systemd/system" "$root/usr/local/bin" "$root/var/lib/cua"
}
run() { # installer arguments
  env -i PATH="$work/bin:$PATH" HOME="$work" FAKE_ROOT="$root" \
    bash "$installer" --binary "$work/spacesd" "$@" >"$work/out" 2>&1
}
mode() { stat -c %a "$1" 2>/dev/null || stat -f %Lp "$1"; }
check() { # name expected actual
  if [ "$2" = "$3" ]; then echo "ok   $1"; else
    echo "FAIL $1: expected [$2], got [$3]"; sed 's/^/     | /' "$work/out"; fail=1
  fi
}

new_root fresh
run --token new; status=$?
check "a first install succeeds" 0 "$status"
check "a first install stores the token" "CUA_ENV_TOKEN=new" "$(cat "$env_file")"
check "a first install's token file is private" 600 "$(mode "$env_file")"

new_root rotate
# No newline at the end, as an editor or a provisioning script may leave it.
printf 'CUA_ENV_TOKEN=old\nCUA_ENV_LOG=debug' >"$env_file"
chmod 0644 "$env_file"
run --token new; status=$?
check "a new token installs" 0 "$status"
check "a new token leaves the file private" 600 "$(mode "$env_file")"
check "a new token replaces the old one" "CUA_ENV_TOKEN=new" "$(grep CUA_ENV_TOKEN "$env_file")"
check "a new token keeps the other settings" "CUA_ENV_LOG=debug" "$(grep CUA_ENV_LOG "$env_file")"
check "no temporary file is left" "spacesd.env" "$(ls -A "$root/etc/cua")"
check "the running service is restarted" "restart cua-spacesd.service" \
  "$(grep '^restart ' "$root/systemctl.log")"

new_root upgrade
printf 'CUA_ENV_TOKEN=old\n' >"$env_file"
chmod 0644 "$env_file"
run; status=$?
check "an upgrade without a token installs" 0 "$status"
check "an upgrade keeps the token" "CUA_ENV_TOKEN=old" "$(cat "$env_file")"
check "an upgrade makes the token file private" 600 "$(mode "$env_file")"
exit "$fail"

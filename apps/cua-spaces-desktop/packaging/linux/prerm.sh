#!/bin/sh
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.
#
# The .deb's pre-removal script (electron-builder deb `fpm`: --before-remove).
#
# Cua Spaces puts things outside /opt that outlive the package: the host
# service ("Set up this machine for unattended access", a systemd user unit
# running a copy of cua-spacesd from ~/.cua) keeps the machine online on the
# Cua relay, the cua daemon keeps the Spaces running, and the app leaves its
# launch-at-login entry and a copy of `cua` in ~/.local/bin. Removing the
# package must turn all of that off, or the machine stays reachable through
# the relay with nobody able to see why (CUA-1521).
#
# Runs for `apt remove` and `apt purge` (both call prerm with "remove"), not
# for an upgrade. For each user it:
#   1. quits the app, which would start the daemon again;
#   2. per cua home (~/.cua and ~/.cua/envs/*), unregisters the machine and
#      the Spaces it provides from the relay, deletes the service and the
#      host's tokens (`cua host remove --uninstalling`), after turning the
#      provided Spaces off, then stops the cua daemon;
#   3. removes launch at login and the `cua` copy the app put on PATH.
# The user's data (~/.cua, the Spaces, settings) stays, as with the macOS
# and Windows uninstalls. Every step is best effort and bounded: a failure
# is said on stderr and never blocks the removal.
#
# dpkg runs this as root, and a home folder belongs to its user, who can put a
# symlink anywhere in it. So root only lists the users. Everything that reads
# or changes a home, or signals a process, is this script run again as that
# user (`--as-user`), with an environment made from the passwd entry: nothing
# a user planted can reach further than the user already could.

APP="/opt/Cua Spaces"
CUA="$APP/resources/native/cua"

say() { echo "cua-spaces: $*" >&2; }

# ---- As root ----------------------------------------------------------------

# The `--as-user` stage for one user: <name> <uid> <home>. In a session of its
# own, without root's terminal, for at most ten minutes.
clean_user() {
  set -- "$1" "$2" "$3" env -i \
    PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
    HOME="$3" USER="$1" LOGNAME="$1" SHELL=/bin/sh \
    XDG_RUNTIME_DIR="/run/user/$2" DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$2/bus" \
    /bin/sh "$SELF" --as-user
  who=$1
  uid=$2
  shift 3
  if [ "$uid" != 0 ]; then
    # Never as root instead: a home that cannot be cleaned as its user stays.
    if ! command -v runuser >/dev/null 2>&1; then
      say "runuser is missing; left what Cua Spaces set up for $who in place"
      return 0
    fi
    set -- runuser -u "$who" -- "$@"
  fi
  (cd / && setsid -w timeout -k 10 600 "$@" </dev/null) || say "could not finish cleaning up for $who"
}

clean_users() {
  getent passwd 2>/dev/null | while IFS=: read -r name _ id _ _ home _; do
    case "$id" in '' | *[!0-9]*) continue ;; esac
    # Real accounts only: root and ordinary users.
    [ "$id" = 0 ] || [ "$id" -ge 1000 ] || continue
    case "$home" in /?*) ;; *) continue ;; esac
    [ -d "$home" ] || continue
    clean_user "$name" "$id" "$home"
  done
}

# ---- As the user (--as-user) ------------------------------------------------

# Whether <pid> is this user's and runs a program under <folder>. By the
# program itself, not the command line, which any process can choose.
runs_from() {
  case "$2" in /?*) ;; *) return 1 ;; esac
  [ "$1" -gt 1 ] && [ "$1" != "$$" ] || return 1
  case "$(readlink "/proc/$1/exe" 2>/dev/null)" in "$2"/*) ;; *) return 1 ;; esac
  # Root may read every process: only its own count.
  [ "$(sed -n 's/^Uid:[[:space:]]*\([0-9]*\).*/\1/p' "/proc/$1/status" 2>/dev/null)" = "$(id -u)" ]
}

# This user's processes that run a program under <folder>, one id per line.
running_from() {
  for proc in /proc/[0-9]*; do
    if runs_from "${proc#/proc/}" "$1"; then echo "${proc#/proc/}"; fi
  done
}

# Ends them: asks, waits up to five seconds, then forces what is left. Each
# one is checked again right before its signal.
stop_running() {
  case "$1" in /?*) ;; *) return 0 ;; esac
  for signal in TERM KILL; do
    pids=$(running_from "$1")
    [ -n "$pids" ] || return 0
    for pid in $pids; do
      if runs_from "$pid" "$1"; then kill -s "$signal" "$pid" 2>/dev/null || true; fi
    done
    n=0
    while [ "$n" -lt 10 ] && [ -n "$(running_from "$1")" ]; do
      sleep 0.5
      n=$((n + 1))
    done
  done
}

# One cua home of this user.
turn_off() {
  ch=$1
  if [ -x "$CUA" ]; then
    if [ -f "$ch/host/config.json" ]; then
      say "turning off unattended access ($ch)"
      if ! CUA_HOME="$ch" timeout -k 5 150 "$CUA" host remove --force --uninstalling; then
        say "could not tell the relay this computer is gone; remove it from Computers in the app or at cua.ai"
      fi
    fi
    # Waits for the daemon to exit, and ends the one it started if it does not.
    CUA_HOME="$ch" timeout -k 5 60 "$CUA" daemon stop >/dev/null 2>&1 || true
  fi
  # Whatever the removal above could not reach: systemd ends every process of
  # the unit. Each home has its own (cua-host ServiceNames, CUA-3512): the
  # staging home's is cua-spacesd-host-staging.
  name=cua-spacesd-host
  case "$ch" in */.cua/envs/staging) name=cua-spacesd-host-staging ;; esac
  if [ -f "$HOME/.config/systemd/user/$name.service" ]; then
    timeout -k 5 20 systemctl --user disable --now "$name" >/dev/null 2>&1 || true
  fi
  # A driver no service manager runs.
  if host=$(cd -- "$ch/host/bin" 2>/dev/null && pwd -P); then stop_running "$host"; fi
}

# Whether <path under home> is reached through a symlink: nothing is deleted there.
has_symlink() {
  at=$HOME
  rest=$1
  while [ -n "$rest" ]; do
    at="$at/${rest%%/*}"
    case "$rest" in */*) rest=${rest#*/} ;; *) rest= ;; esac
    if [ -L "$at" ]; then
      say "left $HOME/$1 in place: $at is a symlink"
      return 0
    fi
  done
  return 1
}

# What the app wrote into this user's home.
clean_home() {
  autostart=.config/autostart/cua-spaces.desktop
  if [ -f "$HOME/$autostart" ] && ! has_symlink "$autostart" && grep -q "cua-spaces" "$HOME/$autostart" 2>/dev/null; then
    rm -f -- "$HOME/$autostart"
  fi
  for name in cua cua-spaces; do
    shim="$HOME/.local/bin/$name"
    if [ -L "$shim" ]; then
      # The link itself goes, never what it points to.
      case "$(readlink "$shim")" in "$APP"/*) has_symlink .local/bin || rm -f -- "$shim" ;; esac
    elif [ -f "$shim" ] && [ -f "$CUA" ] && cmp -s "$shim" "$CUA" 2>/dev/null; then
      has_symlink .local/bin || rm -f -- "$shim"
    fi
  done
  # The copy of cua the daemon runs from when it cannot run from the package.
  data=.local/share/cua-spaces/daemon
  if [ -d "$HOME/$data" ] && ! has_symlink "$data"; then
    if daemon=$(cd -- "$HOME/$data" 2>/dev/null && pwd -P); then stop_running "$daemon"; fi
    rm -rf -- "${HOME:?}/$data"
  fi
}

as_user() {
  case "${HOME:-}" in /?*) ;; *) return 0 ;; esac
  # The app first: a running one would start the daemon again.
  stop_running "$APP"
  for ch in "$HOME/.cua" "$HOME"/.cua/envs/*; do
    if [ -d "$ch" ]; then turn_off "$ch"; fi
  done
  clean_home
}

# -----------------------------------------------------------------------------

case "${1:-}" in
remove | purge)
  # Absolute, as each user's stage starts in /.
  SELF="$(cd -- "$(dirname -- "$0")" && pwd -P)/$(basename -- "$0")"
  clean_users
  ;;
--as-user) as_user ;;
esac

exit 0

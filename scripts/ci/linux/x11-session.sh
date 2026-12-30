#!/usr/bin/env bash
# Run a command on a private, headless X11 desktop: an X server, a session bus,
# Openbox and picom. CUA_E2E_X_SERVER selects the server: xvfb (default) or
# xvnc, which is TigerVNC's Xvnc.
set -euo pipefail

if (($# == 0)); then
  echo "Usage: x11-session.sh <command> [args...]" >&2
  exit 2
fi

# A directory of its own: on a shared host another user's file (or link) at a
# fixed /tmp path would keep openbox and picom from starting, unnoticed.
logs="$(mktemp -d "${TMPDIR:-/tmp}/cua-x11-session.XXXXXX")"
export CUA_X11_SESSION_LOGS="$logs"
echo "x11-session: desktop logs in $logs" >&2

desktop=(
  dbus-run-session -- bash -lc
  'openbox >"$CUA_X11_SESSION_LOGS/openbox.log" 2>&1 &
   picom --backend xrender --config /dev/null >"$CUA_X11_SESSION_LOGS/picom.log" 2>&1 &
   sleep 2
   "$@"'
  x11-session "$@"
)

case "${CUA_E2E_X_SERVER:-xvfb}" in
  xvfb)
    exec xvfb-run -a --server-args="-screen 0 1920x1080x24" "${desktop[@]}"
    ;;
  xvnc)
    log="$logs/xvnc.log"
    display_file="$(mktemp)"
    # No client connects, so the VNC port only listens on loopback.
    Xtigervnc -displayfd 3 -geometry 1920x1080 -depth 24 -SecurityTypes None -localhost yes \
      3>"$display_file" >"$log" 2>&1 &
    server=$!
    trap 'kill "$server" 2>/dev/null || true; wait "$server" 2>/dev/null || true; rm -f "$display_file"' EXIT
    for _ in $(seq 1 100); do
      [[ -s "$display_file" ]] && break
      kill -0 "$server" 2>/dev/null || break
      sleep 0.1
    done
    if [[ ! -s "$display_file" ]]; then
      echo "Xtigervnc did not start:" >&2
      cat "$log" >&2
      exit 1
    fi
    DISPLAY=":$(tr -d '[:space:]' < "$display_file")" "${desktop[@]}"
    ;;
  *)
    echo "unsupported CUA_E2E_X_SERVER: ${CUA_E2E_X_SERVER}" >&2
    exit 2
    ;;
esac

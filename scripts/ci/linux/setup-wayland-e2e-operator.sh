#!/usr/bin/env bash
# Do once, in a disposable GNOME or KDE session, what its user does before the
# driver works there. On both: answer the desktop portal's dialog for input. On
# KDE also: run `cua-driver kwin-capture on`, and answer the portal's dialog for
# the screen cast behind videos (on GNOME the Shell helper provides the frames).
#
# The driver under test opens the real dialogs and saves the portal's restore
# tokens under CUA_E2E_OPERATOR_HOME, where the testkit finds them for every
# daemon it starts. Nothing here is stubbed or preauthorized.
#
# run-rust-e2e-wayland.sh starts the session and names this script in
# CUA_E2E_OPERATOR_SETUP; run-rust-e2e.sh calls it after building the driver.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DRIVER="${CUA_TEST_DRIVER_BIN:?}"
OPERATOR_HOME="${CUA_E2E_OPERATOR_HOME:?}"
LOG="${CUA_E2E_ARTIFACT_DIR:?}/operator-setup.log"
SOCKET="${XDG_RUNTIME_DIR:?}/operator.sock"
TOKENS="${OPERATOR_HOME}/.config/cua-driver"

mkdir -p "${OPERATOR_HOME}"
chmod 700 "${OPERATOR_HOME}"
export CUA_DRIVER_RS_TELEMETRY_ENABLED=false
export CUA_DRIVER_RS_HOME="${OPERATOR_HOME}/.cua-driver"

fail() {
  echo "$1" >&2
  cat "${LOG}" >&2
  exit 1
}

: > "${LOG}"
# The driver keeps its KWin switch under HOME.
export HOME="${OPERATOR_HOME}"
if [[ "${CUA_E2E_COMPOSITOR}" == kwin ]]; then
  # Before XDG_CONFIG_HOME moves: this also refreshes the application cache KWin
  # reads and has KWin start the helper with every session, which belong to the
  # session.
  "${DRIVER}" kwin-capture on >> "${LOG}" 2>&1 || fail "cua-driver kwin-capture on failed"
  "${DRIVER}" kwin-capture status | tee "${CUA_E2E_ARTIFACT_DIR}/kwin-capture-status.txt"
  grep -q '^kwin helper: loaded (protocol 2), starts with KWin$' \
    "${CUA_E2E_ARTIFACT_DIR}/kwin-capture-status.txt" || fail "KWin did not load the Cua helper"
  [[ -s "${OPERATOR_HOME}/.cua-driver/kwin-window-capture" ]] \
    || fail "cua-driver kwin-capture on saved no switch for the tests' drivers"
fi
export XDG_CONFIG_HOME="${OPERATOR_HOME}/.config"

daemon=""
approver=""
trap 'kill ${daemon} ${approver} 2>/dev/null || true' EXIT

CUA_DRIVER_PERMISSION_MODE=unrestricted CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS=1 \
  "${DRIVER}" serve --socket "${SOCKET}" --no-permissions-gate --no-overlay >> "${LOG}" 2>&1 &
daemon=$!
for _ in $(seq 100); do
  [[ -S "${SOCKET}" ]] && break
  kill -0 "${daemon}" 2>/dev/null || fail "the driver exited during operator setup"
  sleep 0.1
done

# consent <request> <token file> <tool> <arguments>: make the call that opens
# the portal's dialog, answer the dialog meanwhile, and require the token.
consent() {
  local what="$1" token="${TOKENS}/$2"
  python3 "${SCRIPT_DIR}/approve-portal-consent.py" "${CUA_E2E_PORTAL_BACKEND:?}" "${what}" \
    >> "${LOG}" 2>&1 &
  approver=$!
  "${DRIVER}" call "$3" "$4" --socket "${SOCKET}" >> "${LOG}" 2>&1 \
    || fail "$3 failed while asking for ${what} consent"
  wait "${approver}" || fail "the portal's ${what} dialog was not approved"
  approver=""
  [[ -s "${token}" ]] || fail "the driver saved no restore token after ${what} consent"
  echo "Operator setup: the portal granted ${what} to the driver"
}

consent input libei-persistent.token click '{"scope":"desktop","x":1900,"y":1060}'
if [[ "${CUA_E2E_COMPOSITOR}" == kwin ]]; then
  consent screen-cast screencast-video.token start_recording \
    "$(jq -nc --arg dir "${XDG_RUNTIME_DIR}/operator-recording" \
      '{output_dir: $dir, record_video: true}')"
  "${DRIVER}" call stop_recording '{}' --socket "${SOCKET}" >> "${LOG}" 2>&1 \
    || fail "stop_recording failed after screen cast consent"
fi

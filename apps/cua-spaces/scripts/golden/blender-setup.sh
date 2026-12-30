#!/usr/bin/env bash
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

#
# blender-setup.sh — non-interactive Blender + blender-mcp setup.
# Target: macOS 26.x, Apple Silicon (arm64)
#
# Installs (all pinned in golden-pins.env, no GUI dialogs):
#   - Blender from the official disk image, checked by SHA-256 and by the
#     Blender Foundation's Apple signature -> /Applications
#   - uv from its release archive, checked by SHA-256
#   - the blender-mcp add-on at a pinned commit, checked by SHA-256, into
#     Blender's user add-ons dir, enabled headlessly
#   - the blender-mcp server, with every dependency pinned by hash, in its own
#     venv (write-agent-mcp.sh points at the installed binary)
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=_verify.sh
. "$HERE/_verify.sh"
# shellcheck source=golden-pins.env
. "$HERE/golden-pins.env"

BLENDER_APP="/Applications/Blender.app"
BLENDER_BIN="${BLENDER_APP}/Contents/MacOS/Blender"
ADDONS_DIR="${HOME}/Library/Application Support/Blender/${BLENDER_SERIES}/scripts/addons"
WORK="$(mktemp -d)"
BIN="${HOME}/.local/bin"
BLENDER_MCP_VENV="${HOME}/.local/share/blender-mcp/venv"

log(){ printf '\n\033[1;36m==> %s\033[0m\n' "$*"; }
cleanup(){ rm -rf "${WORK}" 2>/dev/null || true; }
trap cleanup EXIT

install_blender(){
  # Only an app that passes the signature check is run to ask its version.
  if [ -d "${BLENDER_APP}" ] &&
    verify_apple_signature "${BLENDER_APP}" "${BLENDER_TEAM}" "${BLENDER_BUNDLE_ID}" &&
    "${BLENDER_BIN}" --version 2>/dev/null | grep -Fx "Blender ${BLENDER_VERSION} LTS" >/dev/null; then
    log "Blender ${BLENDER_VERSION} already installed"; return 0
  fi

  local dmg="${WORK}/blender.dmg"
  log "Downloading Blender ${BLENDER_VERSION}"
  fetch_verified "${BLENDER_URL}" "${BLENDER_SHA256}" "${dmg}" || exit 1

  log "Installing Blender.app -> /Applications"
  install_dmg_app "${dmg}" "${BLENDER_APP}" "${BLENDER_TEAM}" "${BLENDER_BUNDLE_ID}" "${WORK}" || exit 1

  [ -x "${BLENDER_BIN}" ] || { echo "Blender binary missing after copy" >&2; exit 1; }
  log "Installed: $("${BLENDER_BIN}" --version | head -1)"
}

install_uv(){
  export PATH="${BIN}:${PATH}"
  local archive="${WORK}/uv.tar.gz" dir="${WORK}/uv"
  log "Installing uv ${UV_VERSION}"
  fetch_verified "${UV_URL}" "${UV_SHA256}" "${archive}" || exit 1
  mkdir -p "${dir}" "${BIN}"
  tar -xzf "${archive}" -C "${dir}" --strip-components 1
  install -m 755 "${dir}/uv" "${dir}/uvx" "${BIN}/"
  log "uv installed: $("${BIN}/uv" --version)"
}

install_addon(){
  log "Installing the blender-mcp add-on (${BLENDER_MCP_COMMIT})"
  fetch_verified "${BLENDER_MCP_ADDON_URL}" "${BLENDER_MCP_ADDON_SHA256}" "${WORK}/addon.py" || exit 1

  # Install as module name 'blender_mcp' (file stem == addon_enable module id)
  mkdir -p "${ADDONS_DIR}"
  cp "${WORK}/addon.py" "${ADDONS_DIR}/blender_mcp.py"
  log "Copied addon.py -> ${ADDONS_DIR}/blender_mcp.py"

  log "Enabling addon (pass 1: from factory settings, non-interactive)"
  "${BLENDER_BIN}" --background -noaudio --factory-startup --python-exit-code 1 --python-expr \
'import bpy
try:
    bpy.ops.preferences.addon_enable(module="blender_mcp")
    bpy.ops.wm.save_userpref()
    print("BLENDER_MCP_ADDON_ENABLED_OK")
except Exception as e:
    print("BLENDER_MCP_ADDON_ENABLE_FAILED:", e); raise'

  # Pass 2, WITHOUT --factory-startup, for the preferences.
  #
  # Blender's splash is a borderless window that takes focus on launch and is
  # never dismissed by anything an agent does; it was on screen for a whole
  # demo run. It used to be turned off in pass 1 above, in the same
  # save_userpref call that enables the addon — and that DOES NOT STICK. Read
  # back from a later process, `show_splash` was still True while the addon
  # enable from the very same write had persisted. A --factory-startup process
  # saves its prefs from factory defaults, and show_splash comes back as one of
  # them. Setting it in a normal (non-factory) session, which loads the file
  # written by pass 1 and rewrites it, does stick.
  log "Suppressing splash + developer UI (pass 2: on the saved preferences)"
  "${BLENDER_BIN}" --background -noaudio --python-exit-code 1 --python-expr \
'import bpy
p = bpy.context.preferences
p.view.show_splash = False
p.view.show_developer_ui = False
bpy.ops.wm.save_userpref()
print("BLENDER_PREFS_SAVED splash=%s" % p.view.show_splash)'

  # Verify in a THIRD process: the only proof that a preference persisted is
  # reading it back from a process that did not write it.
  log "Verifying the saved preferences"
  "${BLENDER_BIN}" --background -noaudio --python-exit-code 1 --python-expr \
'import addon_utils, bpy, sys
enabled = addon_utils.check("blender_mcp")[1]
splash = bpy.context.preferences.view.show_splash
print("BLENDER_VERIFY addon_enabled=%s show_splash=%s" % (enabled, splash))
if not enabled or splash:
    sys.exit(1)'

  log "Addon 'MCP for Blender' installed and enabled; splash suppressed"
}

install_server(){
  log "Installing blender-mcp ${BLENDER_MCP_VERSION} -> ${BLENDER_MCP_VENV}"
  "${BIN}/uv" venv --no-config --managed-python --python "${PYTHON_VERSION}" --clear "${BLENDER_MCP_VENV}"
  "${BIN}/uv" pip install --no-config --python "${BLENDER_MCP_VENV}/bin/python" \
    --require-hashes --only-binary :all: -r "${HERE}/blender-mcp-requirements.txt"
  "${BLENDER_MCP_VENV}/bin/python" -c '
import importlib.metadata, sys
got = importlib.metadata.version("blender-mcp")
sys.exit(None if got == sys.argv[1] else f"blender-mcp is {got}, expected {sys.argv[1]}")
' "${BLENDER_MCP_VERSION}"
  [ -x "${BLENDER_MCP_VENV}/bin/blender-mcp" ] || { echo "blender-mcp binary missing" >&2; exit 1; }
  log "blender-mcp server installed"
}

main(){
  install_blender
  install_uv
  install_addon
  install_server

  cat <<EOF

============================================================================
 DONE. Blender ${BLENDER_VERSION} + blender-mcp installed (Apple Silicon).
============================================================================

STARTING THE SOCKET SERVER (port 9876)
--------------------------------------
Nothing here starts it, and nothing needs to be started by hand: prepare-space.sh
launches Blender at every boot with

  "${BLENDER_BIN}" -noaudio --python ~/.cua/blender-mcp-start.py

and then WAITS for 127.0.0.1:9876 to accept a connection before declaring the
Space ready. This block used to print that command for a human to run, and
because no human ever did, every fresh Space came up with Blender not running
and nothing on 9876 while the skill text claimed otherwise.

  * NOT --background: the server relies on Blender's modal event loop, which
    does not run in background mode.
  * -noaudio: CoreAudio initialisation hangs in this VM without it.
  * HOME must be correct for the process, or Blender cannot find the addon.

THE MCP SERVER (what the agent talks to)
----------------------------------------
Register ${BLENDER_MCP_VENV}/bin/blender-mcp
with the agent (see the golden's write-agent-mcp.sh); do not run it by hand in
a terminal.
============================================================================
EOF
}

main "$@"

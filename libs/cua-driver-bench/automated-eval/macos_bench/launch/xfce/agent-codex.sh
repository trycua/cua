#!/bin/bash
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.
#
# The agent of one Linux XFCE trial driven by the Codex CLI instead of Claude Code: `codex exec` with the driver's
# MCP server and every built-in tool (shell, apply_patch, web search, image viewer, plugins) switched off, so the
# driver is the only way to act. Run it as the COMMAND of xfce_session.py (the session sets CDB_BRIEF_FILE and runs
# it from the trial's output directory):
#
#   python3 launch/xfce_session.py --task MB-11 --run-index 0 --condition foreground --out /tmp/trial \
#       --label cx-cua-driver -- launch/xfce/agent-codex.sh /path/to/cua-driver gpt-5.6-sol
#
# Args: DRIVER_BIN MODEL [PROFILE]. PROFILE (codex or standard) sets CUA_DRIVER_MCP_CLIENT_PROFILE for the driver.
# CODEX_BIN (default codex) must be the Codex CLI under test; CODEX_HOME holds its login (auth.json). The trial's
# own CODEX_HOME copy of config.toml is rewritten here; auth.json in it is kept.
set -euo pipefail
DRIVER=${1:?usage: agent-codex.sh DRIVER_BIN MODEL [PROFILE]}
MODEL=${2:?model}
PROFILE=${3:-}
BRIEF=${CDB_BRIEF_FILE:?CDB_BRIEF_FILE is set by xfce_session.py}
CODEX=${CODEX_BIN:-codex}
export CODEX_HOME=${CODEX_HOME:?CODEX_HOME with auth.json}

{
  echo 'cli_auth_credentials_store = "file"'
  echo 'approval_policy = "never"'
  echo 'sandbox_mode = "danger-full-access"'
  echo 'web_search = "disabled"'
  echo '[features]'
  for f in shell_tool unified_exec view_image multi_agent apps computer_use browser_use in_app_browser plugins \
           goals memories image_generation skill_search tool_suggest hooks shell_snapshot; do
    echo "$f = false"
  done
  echo '[mcp_servers.cua]'
  echo "command = \"$DRIVER\""
  echo 'args = ["mcp"]'
  echo 'tool_timeout_sec = 120'
  echo '[mcp_servers.cua.env]'
  echo "DISPLAY = \"${DISPLAY:-:0}\""
  echo "DBUS_SESSION_BUS_ADDRESS = \"${DBUS_SESSION_BUS_ADDRESS:-}\""
  echo "XDG_RUNTIME_DIR = \"${XDG_RUNTIME_DIR:-}\""
  echo 'CUA_DRIVER_RS_TELEMETRY_ENABLED = "false"'
  echo 'DO_NOT_TRACK = "1"'
  if [ -n "$PROFILE" ]; then echo "CUA_DRIVER_MCP_CLIENT_PROFILE = \"$PROFILE\""; fi
} > "$CODEX_HOME/config.toml"

mkdir -p cwd && cd cwd
exec "$CODEX" exec --skip-git-repo-check --ephemeral --json -m "$MODEL" -c model_reasoning_effort=medium \
  "$(cat "$BRIEF")" > ../agent-transcript.jsonl 2> ../agent-stderr.log

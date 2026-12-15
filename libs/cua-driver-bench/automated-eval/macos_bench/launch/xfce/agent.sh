#!/bin/bash
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.
#
# The agent of one Linux XFCE trial: Claude Code `claude -p` with the driver's MCP server(s) and no other tools,
# exactly the invocation of the macOS, Windows and Hyprland release runs. Run it as the COMMAND of xfce_session.py
# (the session sets CDB_BRIEF_FILE and runs it from the trial's output directory):
#
#   python3 launch/xfce_session.py --task IR-02 --run-index 0 --condition background --out /tmp/trial \
#       --label cua-driver --timeout 360 -- launch/xfce/agent.sh cua-driver
#
# To compare a build, set CDB_DRIVER_BIN to the absolute path in both arms. The experimental arm requires
# 'cua-driver-live {lab_pid}' and optional host grants. Only BenchLab tasks have a single target process.
# The agent needs the claude CLI (Claude Code 2.1.316), ANTHROPIC_API_KEY or a
# logged-in session, and the desktop's environment (DISPLAY, DBUS_SESSION_BUS_ADDRESS; AT-SPI running).
set -euo pipefail
ARM=${1:?usage: agent.sh cua-driver|cua-driver-live|agent-desktop}
CDB_HOME=${CDB_HOME:-$HOME/cdb}
BRIEF=${CDB_BRIEF_FILE:?CDB_BRIEF_FILE is set by xfce_session.py}
CLAUDE=${CLAUDE:-claude}
MODEL=${MODEL:-claude-sonnet-5-5}
TURNS=${TURNS:-45}

case "$ARM" in
  cua-driver|cua-driver-live)
    export CUA_DRIVER_RS_TELEMETRY_ENABLED=false DO_NOT_TRACK=1
    driver=${CDB_DRIVER_BIN:-$CDB_HOME/cua-driver-rs-0.38.0-linux-x86_64/cua-driver}
    args=(mcp)
    if [[ $ARM == cua-driver-live ]]; then
      if [[ ! ${2:-} =~ ^[1-9][0-9]*$ || -z ${CDB_DRIVER_BIN:-} ]]; then
        echo "cua-driver-live needs CDB_DRIVER_BIN and a BenchLab PID" >&2
        exit 2
      fi
      args=(live --pid "$2")
      shift 2
      if [[ $# -eq 1 && $1 == --private-xvfb ]]; then
        args+=("$1")
      elif [[ $# -gt 0 ]]; then
        if [[ ${CDB_CONDITION:-} != foreground ]] ||
          ! { [[ $# -eq 1 && ( $1 == --desktop-hover || $1 == --foreground ) ]] ||
              [[ $# -eq 2 && $1 == --foreground && $2 == --desktop-hover ]]; }; then
          echo "invalid live grant for this condition" >&2
          exit 2
        fi
        args+=("$@")
      fi
    fi
    if [[ $driver != /* || ! -x $driver || ! -f $driver ]]; then
      echo "Cua Driver must be an absolute executable path" >&2
      exit 2
    fi
    python3 - "$driver" "${args[@]}" >mcp.json <<'PY'
import json
import sys
print(json.dumps({"mcpServers": {"cua": {"command": sys.argv[1], "args": sys.argv[2:]}}}))
PY
    ALLOWED=mcp__cua ;;
  agent-desktop)
    export AGENT_DESKTOP_TELEMETRY=0 DO_NOT_TRACK=1
    AD=$CDB_HOME/agent-desktop/node_modules/agent-desktop/bin/agent-desktop-linux-x64
    # Two servers, as on Windows and Hyprland: strict headless (default) and --headed; the agent picks per call.
    cat > mcp.json <<JSON
{"mcpServers": {"agentdesktop": {"command": "$AD", "args": ["mcp"]},
                "agentdesktop_headed": {"command": "$AD", "args": ["mcp", "--headed"]}}}
JSON
    ALLOWED=mcp__agentdesktop,mcp__agentdesktop_headed ;;
  *) echo "unknown arm $ARM" >&2; exit 2 ;;
esac

export MAX_THINKING_TOKENS=16000 DISABLE_AUTOUPDATER=1 CLAUDE_CODE_DISABLE_AUTO_MEMORY=1 \
       CLAUDE_CODE_DISABLE_CLAUDE_MDS=1 DISABLE_TELEMETRY=1
mkdir -p cwd && cd cwd
exec "$CLAUDE" -p "$(cat "$BRIEF")" --model "$MODEL" --effort medium \
  --mcp-config ../mcp.json --strict-mcp-config --tools "" --allowed-tools "$ALLOWED" \
  --permission-mode bypassPermissions --setting-sources project --max-turns "$TURNS" \
  --output-format stream-json --verbose > ../agent-transcript.jsonl 2> ../agent-stderr.log

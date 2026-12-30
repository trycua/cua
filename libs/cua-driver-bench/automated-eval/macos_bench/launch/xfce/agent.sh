#!/bin/bash
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.
#
# The default agent of one Linux XFCE trial: Claude Code `claude -p` with the driver's MCP server(s) and no other tools,
# exactly the invocation of the macOS, Windows and Hyprland release runs. Run it as the COMMAND of xfce_session.py
# (the session sets CDB_BRIEF_FILE and runs it from the trial's output directory):
#
#   python3 launch/xfce_session.py --task IR-02 --run-index 0 --condition background --out /tmp/trial \
#       --label cua-driver --timeout 360 -- launch/xfce/agent.sh cua-driver
#
# To compare a build, set CDB_DRIVER_BIN to the absolute path in both arms. The experimental arm requires
# 'cua-driver-live {lab_pid}' for BenchLab or 'cua-driver-live {app_pids}' for the pack, optionally followed by --foreground.
# In a pack trial each authorized app gets its own named process and independent view IDs.
# For a separate Codex experiment set CDB_XFCE_AGENT=codex and CDB_CODEX_AUTH=chatgpt.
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
    targets=""
    args=()
    if [[ $ARM == cua-driver-live ]]; then
      if [[ -z ${2:-} || -z ${CDB_DRIVER_BIN:-} ]]; then
        echo "cua-driver-live needs CDB_DRIVER_BIN and an authorized target" >&2
        exit 2
      fi
      targets=$2
      shift 2
      if [[ $# -gt 0 ]]; then
        if [[ ${CDB_CONDITION:-} != foreground || $# -ne 1 || $1 != --foreground ]]; then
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
    ALLOWED=$(python3 - "$driver" "$targets" "${args[@]}" <<'PY'
import json
import re
import subprocess
import sys

driver, targets, *grants = sys.argv[1:]
servers = {}
if not targets:
    # The standard arm measures the registry's own tools. A driver that packs
    # them behind apps and computer by default serves them with --legacy-mcp.
    try:
        usage = subprocess.run([driver, "mcp", "--help"], capture_output=True, text=True, timeout=30).stdout
    except (OSError, subprocess.SubprocessError):
        usage = ""
    servers["cua"] = {"command": driver, "args": ["mcp", *(["--legacy-mcp"] if "--legacy-mcp" in usage else [])]}
else:
    seen = set()
    for target in targets.split(","):
        match = re.fullmatch(r"(?:([a-z][a-z0-9_]{0,23})=)?([1-9][0-9]{0,9})", target)
        if not match or (not match[1] and target != targets) or int(match[2]) > 2**31 - 1:
            print("cua-driver-live needs CDB_DRIVER_BIN and distinct authorized app targets", file=sys.stderr)
            sys.exit(2)
        role, pid = match.groups()
        name = f"cua_{role}" if role else "cua"
        if name in servers or pid in seen:
            print("duplicate app target", file=sys.stderr)
            sys.exit(2)
        seen.add(pid)
        servers[name] = {"command": driver, "args": ["live", "--pid", pid, *grants]}
with open("mcp.json", "w", encoding="utf-8") as config:
    json.dump({"mcpServers": servers}, config)
print(",".join(f"mcp__{name}" for name in servers))
PY
    ) ;;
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

case "${CDB_XFCE_AGENT:-claude}" in
  claude) ;;
  codex) exec python3 "$(dirname "$0")/codex_agent.py" ;;
  *) echo "CDB_XFCE_AGENT must be claude or codex" >&2; exit 2 ;;
esac

export MAX_THINKING_TOKENS=16000 DISABLE_AUTOUPDATER=1 CLAUDE_CODE_DISABLE_AUTO_MEMORY=1 \
       CLAUDE_CODE_DISABLE_CLAUDE_MDS=1 DISABLE_TELEMETRY=1
mkdir -p cwd && cd cwd
exec "$CLAUDE" -p "$(cat "$BRIEF")" --model "$MODEL" --effort medium \
  --mcp-config ../mcp.json --strict-mcp-config --tools "" --allowed-tools "$ALLOWED" \
  --permission-mode bypassPermissions --setting-sources project --max-turns "$TURNS" \
  --output-format stream-json --verbose > ../agent-transcript.jsonl 2> ../agent-stderr.log

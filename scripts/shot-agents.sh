#!/usr/bin/env bash
# Recapture apps/cua-spaces/docs/images/spaces-list-agents.png.
#
# Renders the REAL main window (MainWindow, SpaceWindowList,
# SpaceAgentList, TeleportDropZone, the real stylesheet) over data captured live
# from a Space — see src/devtools/agentsShot.tsx for what is real and what is
# stubbed. Offscreen: nothing appears on the operator's desktop.
#
# To refresh the DATA, re-capture src/devtools/realRuns.json (the output of
# agents::parse_runs over a Space's record stream) and realWindows.json first;
# this script only re-renders.
set -euo pipefail
cd "$(dirname "$0")/../apps/cua-spaces"
CHROME="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
OUT="docs/images/spaces-list-agents.png"

LOG="$(mktemp "${TMPDIR:-/tmp}/vite-shot.XXXXXX")"
npx vite --port 5199 --strictPort >"$LOG" 2>&1 &
VITE=$!
trap 'kill "$VITE" 2>/dev/null || true; rm -f "$LOG"' EXIT
# "Port 5199 is already in use" holds the words "ready in" too.
until grep -Eq '(^|[[:space:]])ready in ' "$LOG"; do
  kill -0 "$VITE" 2>/dev/null || { echo "vite did not start:" >&2; cat "$LOG" >&2; exit 1; }
  sleep 1
done

"$CHROME" --headless=new --disable-gpu --hide-scrollbars \
  --force-device-scale-factor=2 --window-size=1040,740 \
  --virtual-time-budget=9000 --screenshot="$OUT" \
  "http://localhost:5199/shot.html" >/dev/null 2>&1
echo "wrote apps/cua-spaces/$OUT"

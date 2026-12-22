#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
set -euo pipefail

src=$(cd "$(dirname "$0")/.." && pwd -P)
driver=$(realpath "${1:?Pass the path to cua-driver}")
[[ -x "$driver" ]]
work=$(mktemp -d "$HOME/cua-steamos.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
mkdir -m 700 "$work/runtime" "$work/home"
"$src/steamos.sh" --build "$work/plugins"
env -i HOME="$work/home" USER="$(id -un)" PATH=/usr/bin:/bin LANG=C.UTF-8 XDG_RUNTIME_DIR="$work/runtime" \
  XDG_SESSION_TYPE=wayland XDG_CURRENT_DESKTOP=KDE XDG_MENU_PREFIX=plasma- LIBGL_ALWAYS_SOFTWARE=1 \
  QT_PLUGIN_PATH="$work/plugins" CUA_DRIVER_RS_ENABLE_WAYLAND=1 CUA_DRIVER_RS_TELEMETRY_ENABLED=0 \
  CUA_DRIVER_RS_UPDATE_CHECK=0 timeout -k 5s 45s dbus-run-session -- bash -s -- "$driver" <<'SESSION'
set -euo pipefail
cd "$HOME"
mkdir -p .config .local/share/applications
printf '[Plugins]\noverviewEnabled=false\n' > .config/kwinrc
kwin_wayland_wrapper --virtual --no-lockscreen --no-kactivities --no-global-shortcuts --xwayland &
wrapper=$!
cleanup() {
  kill "$wrapper" 2>/dev/null || true
  wait "$wrapper" || true
}
trap cleanup EXIT
gdbus wait --session -t 10 org.kde.KWin
owner() { qdbus6 org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus.GetConnectionUnixProcessID "$1"; }
kwin=$(owner org.kde.KWin)
[[ $(ps -p "$kwin" -o ppid= | tr -d ' ') == "$wrapper" ]]
export WAYLAND_DISPLAY=wayland-0
[[ -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ]]
qdbus6 org.kde.KWin /Effects org.kde.kwin.Effects.listOfEffects | grep -Fx cua_kwin_target_helper
"$1" kwin-capture on
gdbus wait --session -t 5 org.cua.KWinTarget
[[ $(owner org.cua.KWinTarget) == "$kwin" ]]
[[ $(qdbus6 org.cua.KWinTarget /org/cua/KWinTarget GetVersion) == 2 ]]
"$1" kwin-capture status | grep -Fx 'kwin helper: loaded (protocol 2), starts with KWin'
"$1" kwin-capture off
[[ $(qdbus6 org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus.NameHasOwner org.cua.KWinTarget) == false ]]
[[ ! -e .local/share/applications/ai.cua.driver.desktop ]]
if grep -q cua_kwin_target_helperEnabled .config/kwinrc; then exit 1; fi
echo 'PASS SteamOS helper discovery, protocol, owner and cleanup'
SESSION

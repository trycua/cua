#!/usr/bin/env bash
# Container-only session: no host desktop sockets, devices, credentials, or network.
set -euo pipefail
export HOME=/out/home TMPDIR=/out/tmp XDG_RUNTIME_DIR=/out/run
mkdir -p "$HOME" "$TMPDIR" "$XDG_RUNTIME_DIR"; chmod 700 "$XDG_RUNTIME_DIR"
export WAYLAND_DISPLAY=cua-transport-test XDG_SESSION_TYPE=wayland XDG_CURRENT_DESKTOP=KDE
export CUA_DRIVER_RS_ENABLE_WAYLAND=1 CUA_DRIVER_RS_TELEMETRY_ENABLED=0 LIBGL_ALWAYS_SOFTWARE=1
unset DISPLAY
sha256sum /driver/cua-driver | tee /out/binary.sha256
[[ $(sha256sum /driver/cua-driver | cut -d' ' -f1) == f7f11e99f6b9a0bdae3f4485449128426229197698e772ac7801f7afbfb87632 ]]
cp /usr/bin/kwin_wayland /out/kwin_wayland
/out/kwin_wayland --version > /out/kwin-version.txt 2>&1
bash /helper/install.sh > /out/helper-install.stdout 2> /out/helper-install.stderr
mkdir -p -m1777 /tmp/.X11-unix
KWIN_WAYLAND_NO_PERMISSION_CHECKS=1 KWIN_SCREENSHOT_NO_PERMISSION_CHECKS=1 /out/kwin_wayland --virtual --socket "$WAYLAND_DISPLAY" --width 1280 --height 800 > /out/kwin.log 2>&1 &
kwin=$!
trap 'kill $(jobs -p) 2>/dev/null || true; wait 2>/dev/null || true' EXIT
for _ in $(seq 100); do
  qdbus6 org.kde.KWin /Effects org.kde.kwin.Effects.loadEffect cua_kwin_target_helper >/dev/null 2>&1 || true
  qdbus6 org.cua.KWinTarget /org/cua/KWinTarget GetVersion > /out/helper-version.txt 2>/dev/null && break
  sleep .2
done
[[ $(cat /out/helper-version.txt) == 2 ]]
/driver/cua-driver kwin-capture on > /out/driver-helper-enable.txt 2>&1
/driver/cua-driver kwin-capture status > /out/driver-helper-status.txt 2>&1
stat -c '%u %a %n' /out/kwin_wayland > /out/kwin-stat.txt
gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus --method org.freedesktop.DBus.GetNameOwner org.kde.KWin > /out/kwin-owner.txt
GDK_BACKEND=wayland python3 /test/receiver.py A /out > /out/receiver-A.stdout 2> /out/receiver-A.stderr &
GDK_BACKEND=wayland python3 /test/receiver.py B /out > /out/receiver-B.stdout 2> /out/receiver-B.stderr &
python3 /helper/tests/eis_proxy.py "$XDG_RUNTIME_DIR/eis-0" > /out/eis.stdout 2> /out/eis.stderr &
export LIBEI_SOCKET="$XDG_RUNTIME_DIR/eis-0"
for _ in $(seq 100); do [[ -f /out/A.state.json && -f /out/B.state.json && -S $LIBEI_SOCKET ]] && break; sleep .2; done
sleep 1
python3 /test/client_test.py "$@"

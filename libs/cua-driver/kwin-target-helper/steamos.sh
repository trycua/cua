#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
set -euo pipefail

src=$(cd "$(dirname "$0")" && pwd -P)
unit=plasma-kwin_wayland.service
root=.local/lib/cua-driver/qt6
dropin="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/$unit.d/cua-kwin-target.conf"
plugin=kwin/effects/plugins/cua_kwin_target_helper.so
target="$HOME/$root/$plugin"
config=$(printf '[Service]\nEnvironment="QT_PLUGIN_PATH=%%h/%s"' "$root")

fail() { echo "$*" >&2; exit 1; }
[[ $EUID != 0 ]] || fail "Run as your Plasma desktop user."
case "${1:-}" in
  --install|--uninstall) [[ $# == 1 ]] || exit 2 ;;
  --build) [[ $# == 2 && -n "$2" ]] || fail "Specify a Qt plugin output directory." ;;
  *) fail "Usage: $0 --build <directory> | --install | --uninstall" ;;
esac
if [[ $1 != --build ]]; then
  [[ ! -L "$dropin" && ! -L "$target" ]] || fail "Refusing to replace a symlink."
  if [[ -e "$dropin" ]]; then
    [[ $(cat "$dropin") == "$config" ]] || fail "Keeping the modified $dropin"
  elif [[ -e "$target" ]]; then
    fail "Keeping the existing $target without a matching service configuration."
  fi
  if [[ $1 == --uninstall ]]; then
    if qdbus6 org.kde.KWin /Effects org.kde.kwin.Effects.loadedEffects 2>/dev/null | grep -Fx cua_kwin_target_helper >/dev/null; then
      fail "Run cua-driver kwin-capture off before removing the loaded helper."
    fi
    rm -f -- "$target" "$dropin"
    systemctl --user daemon-reload
    exit 0
  fi
  systemctl --user cat "$unit" >/dev/null
  manager=$(systemctl --user show-environment)
  service=$(systemctl --user show "$unit" -p Environment --value)
  if printf '%s\n' "$manager" | grep '^QT_PLUGIN_PATH=' >/dev/null ||
     printf '%s\n' "$service" | tr ' ' '\n' | grep '^QT_PLUGIN_PATH=' | grep -Fxv "QT_PLUGIN_PATH=$HOME/$root" >/dev/null; then
    fail "A custom QT_PLUGIN_PATH is already set. Preserve it and add the --build directory manually."
  fi
else
  target="$2/$plugin"
  [[ ! -e "$target" && ! -L "$target" ]] || fail "Keeping the existing $target"
fi

grep -Fxq ID=steamos /etc/os-release || fail "Use install.sh on distributions with development packages."
command -v g++ >/dev/null || fail "Put a C++20 g++ toolchain on PATH first."
work=$(mktemp -d)
staged=
cleanup() {
  rm -rf -- "$work"
  if [[ -n ${staged:-} ]]; then rm -f -- "$staged"; fi
}
trap cleanup EXIT
packages=(kwin qt6-base qt6-declarative kcoreaddons kconfig kglobalaccel kwindowsystem kcolorscheme
  kdecoration libepoxy libxcb libxkbcommon xorgproto wayland libdrm kservice libglvnd kscreenlocker
  plasma-activities libinput libevdev xcb-util-wm xcb-util-keysyms libdisplay-info lcms2 vulkan-headers)
pacman -Spdd --print-format '%n %v %l %h' "${packages[@]}" > "$work/packages"
fetch_headers() {
  local name=$1 version=$2 url=$3 sum=$4 archive="$work/$1.pkg"
  if [[ "$name" != vulkan-headers && $(pacman -Q "$name") != "$name $version" ]]; then
    echo "$name $version does not match the installed system. Check the SteamOS version and package database." >&2
    return 1
  fi
  [[ "$sum" =~ ^[0-9a-f]{64}$ ]] || return 1
  # pacman prints a file:// URL for a package already in its cache.
  curl -fsSL --proto '=https,file' --retry 2 --max-time 120 "$url" -o "$archive"
  printf '%s  %s\n' "$sum" "$archive" | sha256sum --check --status
}
export work
export -f fetch_headers
xargs -n4 -P4 bash -ec 'fetch_headers "$@"' _ < "$work/packages"
for name in "${packages[@]}"; do bsdtar -xf "$work/$name.pkg" -C "$work" usr/include/; done
inc="$work/usr/include"
flags=(-DNDEBUG -DQT_NO_DEBUG -DQT_CORE_LIB -DQT_GUI_LIB -DQT_WIDGETS_LIB -DQT_DBUS_LIB "-I$src" "-I$work")
for dir in "$inc" "$inc"/{kwin,qt6,KF6,KDecoration3,PlasmaActivities,libdrm,libevdev-1.0} "$inc"/KF6/K* "$inc"/qt6/Qt*; do
  flags+=("-I$dir")
done
/usr/lib/qt6/moc "${flags[@]}" "$src/kwin_target_helper.cpp" -o "$work/kwin_target_helper.moc"
g++ -std=c++20 -O2 -fPIC -fvisibility=hidden -fvisibility-inlines-hidden "${flags[@]}" -c "$src/kwin_target_helper.cpp" -o "$work/helper.o"
/usr/bin/ld -shared -z now -z relro -z defs --as-needed -o "$work/helper.so" \
  "$(g++ -print-file-name=crtbeginS.o)" "$work/helper.o" \
  /usr/lib/lib{kwin,KF6CoreAddons,KF6ConfigCore,Qt6DBus,Qt6Widgets,Qt6Gui,Qt6Core}.so \
  /usr/lib/libstdc++.so.6 /usr/lib/libgcc_s.so.1 /usr/lib/libc.so.6 "$(g++ -print-file-name=crtendS.o)"
/usr/bin/ldd -r "$work/helper.so" > "$work/libs" 2>&1
if grep -Ev 'linux-vdso|=> /usr/lib/|/lib64/ld-linux' "$work/libs"; then fail "Unexpected or unresolved dependency."; fi

# The drop-in marks the plugin as ours, so it goes in first and comes out last:
# an interrupted run can then be repeated or uninstalled.
if [[ $1 == --install ]]; then
  mkdir -p "$(dirname "$dropin")"
  staged=$(mktemp "$dropin.XXXXXX")
  printf '%s\n' "$config" > "$staged"
  mv -T "$staged" "$dropin"
fi
mkdir -p -m 700 "$(dirname "$target")"
staged=$(mktemp "$target.XXXXXX")
install -m 644 "$work/helper.so" "$staged"
mv -T "$staged" "$target"
sha256sum "$target"
if [[ $1 == --install ]]; then
  systemctl --user daemon-reload
  echo "At your next Plasma login, run cua-driver kwin-capture on to load the helper."
fi

# Cua KWin target helper

This is an **optional KDE Plasma/KWin Wayland integration**. It is not part of
the portable `cua-driver` binary and must be built against the user's installed
KWin/Qt/KF6 development files. Do not use a helper built for a different KWin
or Qt ABI.

The helper provides trusted KWin window identity and state metadata: stable
opaque tokens, PID, geometry, active/minimized state, and stacking order.
Protocol 2 adds an **input gate** that binds Cua Driver's input to one exact
window. The helper never creates, injects, or changes input, and it exposes no
window activation.

## SteamOS Desktop Mode

On x86-64 SteamOS with Plasma 6, put a C++20 `g++` toolchain on your path
and run `./steamos.sh --install` as your desktop user. The script downloads
development headers into a temporary directory, checks package versions and
SHA-256 digests against pacman, and links against SteamOS libraries. If
pacman's repository and installed versions differ, use matching SteamOS
packages before building. The base system stays read-only.

The script installs the effect under `~/.local/lib/cua-driver/qt6` and adds
that path to the user service for KWin alone. It leaves capture off on a
fresh install. At your next Plasma login, run `cua-driver kwin-capture on`
if you want desktop capture and the helper. Confirm protocol 2 with
`cua-driver kwin-capture status`. Foreground input may bring up a separate
Remote Desktop prompt on the physical desktop. Check the target window
before retrying a timed-out action.

Rebuild after KWin or Qt upgrades. To remove the installation, run
`cua-driver kwin-capture off` and then `./steamos.sh --uninstall`.
If the service already sets `QT_PLUGIN_PATH`, build with
`./steamos.sh --build <directory>` and add that directory to your existing
path. To test discovery without affecting the desktop, run
`tests/steamos.sh /absolute/path/to/cua-driver`.

## Requirements

- KDE Plasma/KWin 6 with a matching KWin development package
- Qt 6 development files
- ECM/KF6CoreAddons development files
- CMake 3.21 or newer
- a running Wayland KWin session for loading/testing

Install the distribution's matching development packages (their names vary;
`tests/Containerfile*` list them for Ubuntu, Debian and Fedora), then run:

```bash
./install.sh
```

It builds the helper against this machine's KWin, installs it system-wide (it
asks for root), and runs `cua-driver kwin-capture on`. That command loads the
helper into the running KWin and has KWin start it with every session, so
nothing needs repeating after a login. `cua-driver kwin-capture status` shows
whether the helper is installed, loaded, and set to start. `./install.sh
--uninstall` turns it off and removes it.

Run `./install.sh` again after a KWin upgrade: KWin loads only a helper built
for its own version, and the status then reads "installed but not loaded".

The helper must match the KWin process that is running, not the one on disk.
Installing the KWin development packages can itself upgrade the on-disk
`kwin-wayland` (for example from the distribution's `-updates` pocket) while
the older KWin keeps running. The helper then builds for the newer version and
stays "installed but not loaded", even after `cua-driver kwin-capture on`,
until the session runs that KWin. Log out and back in, then check
`cua-driver kwin-capture status` again before concluding the build failed.

The script installs one file in KWin's effect plugin namespace:

```text
<qt6 plugin dir>/kwin/effects/plugins/cua_kwin_target_helper.so
```

To build without installing:

```bash
cmake -S . -B build -DCMAKE_BUILD_TYPE=Release
cmake --build build --parallel
```

Never copy the module into an arbitrary plugin directory and never overwrite
a file that is not this helper.

The helper exposes the Cua-owned service `org.cua.KWinTarget` only while the
effect is loaded by the current `kwin_wayland` process. Verify the service
owner, protocol version, and target snapshots before trusting identity data.
The exported D-Bus surface:

| Method | Since | Returns |
|---|---|---|
| `GetVersion()` | 1 | the protocol version |
| `GetWindows()` | 1 | window snapshots (protocol 2 adds each window's KWin `uuid`; current helpers also add `surface`, the client's surface including any shadow it draws) |
| `GetPopups()` | optional on 2 | visible popups with a verified same-PID chain to their active top-level (UUID, parent UUID, PID and stacking order). Without this method the driver lists only top-level windows. |
| `GetFocus(uuid)` | 2 | whether keyboard and pointer focus are on that window or its transients |
| `ArmInput(uuid, client)` | 2 | an input gate id, or an error |
| `GetInputGate(id)` | 2 | how many events the gate let through and held back |
| `DisarmInput(id)` | 2 | the same counts, and removes the gate |
| `CloseInput()` | 2 | refuses new gates until the caller's connection closes, or an error while a gate is armed or another caller holds the close |

## Input safety boundary

Portal/libei events are delivered according to compositor focus when KWin
processes them. A focus check immediately before dispatch cannot bind the later
event to that target, so adding more checks does not remove the race.

The input gate binds the event itself instead. It is a KWin input filter: KWin
runs it on its main thread for each event, after resolving where the event goes
and before any window receives it. While a gate is armed for a window, an event
from one of the driver's own libei devices passes only when the keyboard or
pointer focus it would go to is that window or one of its transients (menus,
popups, dialogs). This holds for native Wayland windows and for Xwayland
windows (Java, Wine and other X11-only apps) alike. Any other event is held back and counted, and Cua Driver fails
the action with `input_interrupted` instead of reporting success. A release
follows its press, so no key or button is left held down.

KWin can route pointer events to server-side decorations. The gate accepts
motion and button presses on the armed window's own decoration only. During
an interactive move or resize, motion passes only while that exact window
is moving or resizing and a button accepted by the gate is still down.

Limits of the gate:

- It gates only devices whose libei client name starts with `cua-driver `
  followed by the arming client's name, so it can never hold back another
  program's input or the user's own keyboard and mouse.
- `ArmInput` refuses when that client has no connected libei device, when
  another gate is armed, or when the window is gone.
- A gate lasts until `DisarmInput` or until the D-Bus connection that armed it
  closes, so a driver that dies mid-action leaves nothing armed.
- Unloading the effect removes the filter. `cua-driver kwin-capture off` calls
  `CloseInput` first and unloads on the same connection, so it refuses, with
  nothing changed, while a gate is armed, and no new gate arms until it is
  done. One caller holds the close at a time, and it lifts when that caller's
  connection closes. Unloading the effect any other way (System
  Settings, `qdbus6`) mid-action removes the gate, and the driver then fails
  the action with `input_unverified`.
- KWin moves the pointer and updates keyboard modifier state before filters
  run. A held-back event can still move the cursor or briefly change the
  modifier state another window sees, but never delivers a key, button, motion,
  or scroll to it.
- Text a libei client sends as a string (`ei_text`, KWin 6.8 and newer) goes
  to KWin's input method without passing any input filter, so the gate never
  sees it. While a gate is armed, Cua Driver sends text only as key presses on
  the active layout, and refuses text the layout has no key for.

## Testing the input gate

`tests/run.sh` is an opt-in test that never touches your desktop session. It
builds a container image with KWin, builds the helper against it, and starts a headless KWin on the container's own D-Bus with three windows
that log every key and click they receive: two native Wayland windows and one
that runs under Xwayland.

```bash
tests/run.sh                        # gate suite: the helper with a raw libei client
tests/run.sh path/to/cua-driver     # also the driver suite
DISTRO=debian13 tests/run.sh ...    # KWin 6.3 instead of Ubuntu 26.04's 6.6
DISTRO=fedora45 tests/run.sh ...    # KWin 6.8, which offers ei_text
```

The driver suite needs a `--features portal-input` build compatible with the
image's glibc. A build from Debian 13 runs on all three. The driver loads
`libXtst.so.6` at startup even on Wayland, so the images install `libxtst6`
on Ubuntu and Debian and `libXtst` on Fedora.

The suite checks that typing, a pixel click and a key press reach the named
window while another window is active (typing and a click also for the Xwayland
window), that stealing focus mid-typing fails the
call with `input_interrupted` while the other window receives nothing, that
background input stays refused, and that input is refused once the helper is
unloaded. It needs podman or docker, and `/dev/dri` for the window capture the
pixel click reads first.

The headless KWin runs with its Wayland and screenshot permission checks off,
because those read KDE's application cache, which the throwaway session never
builds. They gate which programs may list and capture windows, not input.

## ABI and rollback

The module is compositor/Qt ABI-specific. Rebuild after Plasma/KWin or Qt
upgrades. To roll back a user-local test installation, unload the effect and
remove only the exact module installed by that test; do not remove KWin or
change the desktop session. The portable Cua Driver continues to build without
this optional helper and without KWin development packages.

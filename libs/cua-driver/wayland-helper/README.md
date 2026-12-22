# cua WinRects: GNOME Shell helper extension (Wayland)

WinRects lets Cua Driver read window positions, activate a specific
window, capture the desktop or a single window, and draw the agent cursor
on GNOME Mutter Wayland.

> [!WARNING]
> Use WinRects only on **GNOME Shell 45–49**. Keep it **disabled on 50+**
> because earlier versions could end a desktop session. If an older copy
> is active, the host operator should run `gnome-extensions disable winrects@cua`
> before further diagnostics. Replacing files does not unload the extension.

Run `gnome-shell --version` before [installing](#install). To select native
Wayland, set `CUA_DRIVER_RS_ENABLE_WAYLAND=1` before starting the driver.
The default XWayland runtime can see only X11 clients.

## GNOME Shell compatibility

The helper targets Shell 45–49. On Shell 50+ leave it disabled even if
another application installs it under the same UUID. Check its status
after a desktop upgrade. Accessibility-only workflows can still work
without the extension.

## Session bus API

The extension serves `org.cua.WinRects` on the graphical user's session bus.

- `GetVersion() -> uint`: a browser-sensitive API version. cua-driver only
  accepts it after resolving the immutable D-Bus owner and proving the owner is
  the current user's system-installed `gnome-shell` process.
- `GetRects() -> json` reports frame geometry, surface buffer origin and
  focus per window. Use the frame origin for placement. The buffer origin
  maps AT-SPI `CoordType::Window` bounds into desktop coordinates when
  the driver can establish the matching top-level. The two origins may
  differ for client-side shadows.
- `Activate(id) -> bool`: activate one Shell stable-sequence window and report
  whether the request was accepted. cua-driver verifies focus through a second
  `GetRects` snapshot before sending focus-bound portal/libei input, preventing
  input from leaking into whichever application happened to be focused.
- `Move(id,x,y) -> bool` (API 13): place a window on the screen, which a
  Wayland client cannot ask for itself. `x`/`y` are the frame top-left corner in
  logical stage coordinates, the same space `GetRects` reports. Use the same
  stable sequence as `Activate`. A maximized window is unmaximized first, because
  Mutter ignores a geometry request while maximized. The call answers whether
  the request was accepted, not where the window landed: read a fresh
  `GetRects` afterwards, the same accepted-then-verify contract `Activate`
  already uses. Refused (with `false`) for a fullscreen window, for a window
  that does not allow moving, and for an id that is no longer mapped.
  Resizing is deliberately not offered: a Wayland client owns its own size, and
  `move_resize_frame` on it sends a `xdg_toplevel.configure` the client is free
  to ignore, so a `Resize` method would report success while nothing changed.
- `Capture() -> png_base64` supplies full desktop frames for desktop
  screenshots and display video. Window screenshots require `CaptureWindow`.
- `MoveCursor(x,y)` / `ClickPulse(x,y)` / `HideCursor()`: position and hide
  the agent cursor as a Clutter actor on the compositor stage.
- `SetCursorState(action,delivery,target,active)`: render the same 12 semantic
  action states as the cross-platform `cua.default` cursor theme. Delivery and
  target context appears as host-owned chips in the session badge rather than
  pointer-relative theme artwork. This contract requires helper v8.
- `SetCursorColor(fill_color)`: apply the stable per-session fill selected by
  cua-driver. The helper validates the `#RRGGBB` value, updates the matching
  glow, and keeps a white pointer outline.
- `PlayCursorPath(track_json)` (API 11): play one planned move as poses
  (`[t, x, y, float_dx, float_dy, rotation]` samples, the arrival time and
  the float clock `[phase, hold, from]` at the last sample) from cua-driver's
  shared motion planner, so the cursor follows the same path, float and
  `cursor.rotate` turn as on every other desktop. The helper interpolates the
  samples, then carries the float on at rest from that clock, so its phase
  never restarts. It plans nothing itself. A single sample is a snap. A click
  or an action cue at rest eases the float out and holds it at 0.
- `SetCursorLook(look_json)` (API 11): the float (loop length, sway, bob,
  lift, tilt and the rest envelope; `null` for `cursor.float off`) and the
  `cursor.halo` glow (colour,
  radius, peak opacity, gradient stops, body offset). Until a driver sends a
  look, the helper keeps its older glow. Both methods validate every field
  and ignore malformed input.
- `CaptureWindow(id,pid) -> png_base64` (API 9): snapshot one window's own
  compositor actor (`paint_to_content`), not the stage, so a covering window
  never shows and the target is not activated. `pid` 0 skips the owner check.
  A 1x1 transparent clone keeps Mutter painting a fully covered window and
  expires 4 s after the last capture. Refused while the screen is locked, for
  minimized windows, and above 32 MiB.
- `CaptureWindowPreview(id,pid,max_dimension) -> (png_base64, width, height)`
  (API 10): the same capture, downscaled on the GPU so its long edge is at
  most `max_dimension` (1 to 4096). `width`/`height` are the window's
  full-size pixels, which cua-driver reports as the original size. cua-driver
  removes GNOME's per-capture `Creation Time` PNG chunk, so identical frames
  are byte-identical.

The extension runs inside Shell. Its capture methods do not need a
portal grant. Foreground input through RemoteDesktop/libei still needs
its own authorization.

## Install

On GNOME Shell 45–49, run these commands as the desktop user. Both the
standalone installer and the release updater skip unsupported Shell
versions. The standalone installer also refuses an unknown version.
`--force` can replace a newer helper on a supported Shell only.

```
~/.cua-driver/packages/current/wayland-helper/install.sh
# From a source checkout, use ./install.sh in this directory.
# then log out/in once (GNOME loads extensions only at session startup)
gnome-extensions info winrects@cua
```

After a fresh login, check for `State: ACTIVE`. Verify the **loaded**
API with the command below, then use `cua-driver doctor --json` and
`check_permissions` on the actual runtime. Without WinRects some apps
still expose AT-SPI controls. Shell-backed geometry, activation and
actor capture are unavailable.

```sh
gdbus call --session --dest org.cua.WinRects --object-path /org/cua/WinRects --method org.cua.WinRects.GetVersion
```

Window screenshots use the actor API (9+). If the running version is
too old or the window cannot be verified, `get_window_state` can return
`screenshot_error.code` such as `surface_identity_unproven` alongside the
accessibility tree. An occluded stage crop could show a different app.
The driver leaves the image out in that case. For `set_window_frame`,
provide the current width and height and verify the resulting position.
This move requires API 13 or newer.

The semantic cursor needs API 8. Pose tracks and appearance controls need
API 11. Where available, the driver prefers the semantic Shell cursor,
then layer shell, then the legacy Shell cursor.

Browser setup and consent are held to a stricter boundary: helper API v4 or
newer must be served by the verified GNOME Shell owner. The driver addresses
that owner's unique D-Bus name, so another same-session process cannot replace
the public name between verification and an activation request. One exact
target is activated only for the bounded operation, then the previously
focused Shell window is restored and verified.

## Versions and other apps that bundle the helper

The extension is identified by its UUID, `winrects@cua`, and serves the
session-bus name `org.cua.WinRects`. Other apps ship the same helper: T3 Code
bundles it with its Linux build of Cua Driver. Keeping one UUID is deliberate.
Two copies under different UUIDs would both be enabled and race for the same
bus name and object path, and which one answered would be undefined. With one
UUID there is exactly one installed copy per user, and the rules below let
any copy serve every client:

- `GetVersion()` returns an integer API version, and `metadata.json`
  `"version"` carries the same number.
- API versions only add methods. A method never changes or disappears in a
  later version, so a newer helper serves every older client. Clients gate
  each feature on `GetVersion()`.
- A version number names one method set everywhere. Versions 9 and 10 were
  first defined in T3 Code's Linux patch to Cua Driver 0.34.0
  ([pingdotgg/t3code#16975](https://github.com/pingdotgg/t3code/pull/16975))
  and are adopted here unchanged, so T3 Code's v10 and this v10 are
  API-compatible (the safety restriction above differs). Coordinate any new number with apps that bundle the helper.
- Installers never downgrade. `install.sh` and the cua-driver installers keep
  an installed helper whose version is newer than the bundled one, and say so.
  `install.sh --force` replaces it anyway.

| Version | Adds                                                               |
| ------- | ------------------------------------------------------------------ |
| 8       | The semantic `SetCursorState` contract; shipped by Cua Driver 0.34 |
| 9       | `CaptureWindow(id,pid)`                                            |
| 10      | `CaptureWindowPreview(id,pid,max_dimension)`                       |
| 11      | `PlayCursorPath` and `SetCursorLook`                               |
| 13      | `Move` for position changes                                        |

Cua Driver 0.34 and earlier bundle v8 or older, and their installers overwrite
an installed helper unconditionally. Running one of those installers after an app
installed v10 downgrades the helper until the newer app reinstalls it.

## Removal

The driver uninstaller disables and removes an unchanged copy that the
driver installed and marked as its own. It preserves unmarked and edited
copies. Check whether another app still uses the extension before removing
a shared copy. Log out and back in to unload the old code.

## Other compositors

Sway uses its own IPC for focus and placement. Virtual pointer, keyboard,
screen capture and layer shell each depend on advertised protocols.
KDE Plasma has a separate [KWin effect](../kwin-target-helper). Targeted
raw foreground input requires its protocol 2 gate and usable libei input.
The KWin capture setting alone does not authorize or target raw input.
See the [Linux support matrix](https://cua.ai/docs/cua-driver/concepts/platform-support#linux-window-systems).

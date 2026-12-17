# cua WinRects: GNOME Shell helper extension (Wayland)

A small GNOME Shell extension that lets cua-driver get **pixel coordinates**,
activate an exact target window, capture the compositor stage, and draw the
**agent cursor** on GNOME Mutter Wayland. A normal Wayland client cannot do
these things globally.

It exposes `org.cua.WinRects` on the session bus:

- `GetVersion() -> uint`: a browser-sensitive API version. cua-driver only
  accepts it after resolving the immutable D-Bus owner and proving the owner is
  the current user's system-installed `gnome-shell` process.
- `GetRects() -> json`: every window's frame geometry and surface-buffer
  origin. cua-driver combines the buffer origin with AT-SPI
  `CoordType::Window` per-widget coords: `screen = origin + window_xy`. This is
  the GNOME analogue of the X11 `_GTK_FRAME_EXTENTS` reconstruction (AT-SPI's
  `CoordType::Screen` is `(0,0)` for every widget on Mutter). Keeping the frame
  and buffer origins separate accounts for GTK client-side shadows.
- `Activate(id) -> bool`: activate one Shell stable-sequence window and report
  whether the request was accepted. cua-driver verifies focus through a second
  `GetRects` snapshot before sending focus-bound portal/libei input, preventing
  input from leaking into whichever application happened to be focused.
- `Move(id,x,y) -> bool` (API 13): place a window on the screen, which a
  Wayland client cannot ask for itself. `x`/`y` are the frame top-left corner in
  stage pixels, the same space `GetRects` reports; the id is the same stable
  sequence `Activate` takes. A maximized window is unmaximized first, because
  Mutter ignores a geometry request while maximized. The call answers whether
  the request was accepted, not where the window landed: read a fresh
  `GetRects` afterwards, the same accepted-then-verify contract `Activate`
  already uses. Refused (with `false`) for a fullscreen window, for a window
  that does not allow moving, and for an id that is no longer mapped.
  Resizing is deliberately not offered: a Wayland client owns its own size, and
  `move_resize_frame` on it sends a `xdg_toplevel.configure` the client is free
  to ignore, so a `Resize` method would report success while nothing changed.
- `Capture() -> png_base64`: capture the compositor stage through Shell's
  screenshot API. cua-driver crops it with the same authoritative geometry. On
  GNOME 50 this fails closed with `CaptureFailed` before any offscreen render
  (see [Compatibility](#gnome-shell-compatibility)).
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
  minimized windows, and above 32 MiB. On GNOME 50 this fails closed with
  `CaptureFailed` before any offscreen render (see
  [Compatibility](#gnome-shell-compatibility)).
- `CaptureWindowPreview(id,pid,max_dimension) -> (png_base64, width, height)`
  (API 10): the same capture, downscaled on the GPU so its long edge is at
  most `max_dimension` (1 to 4096). `width`/`height` are the window's
  full-size pixels, which cua-driver reports as the original size. cua-driver
  removes GNOME's per-capture `Creation Time` PNG chunk, so identical frames
  are byte-identical. On GNOME 50 this fails closed with `CaptureFailed` before
  any offscreen render (see [Compatibility](#gnome-shell-compatibility)).

It runs in the shell's privileged context, so **no xdg-desktop-portal grant** is
needed (unlike libei/RemoteDesktop).

## GNOME Shell compatibility

GNOME 45–50 are supported by helper v14. GNOME 51 and newer are refused:
`enable()` fails with a clear error until the helper is ported and tested there.

On GNOME 50, capture fails closed. `Capture`, `CaptureWindow`, and
`CaptureWindowPreview` each return the D-Bus error `org.cua.WinRects.CaptureFailed`
before calling `Shell.Screenshot`, `paint_to_content`, `composite_to_stream`, or
any other offscreen render. This is deliberate. GNOME 50 removed the X11
compositor paths, and Mutter's offscreen capture path has a documented
NULL-shaped-texture crash when an Xwayland window's shaped texture is
temporarily NULL (upstream Mutter issue #5278, open and unmerged). cua-driver
issue [#3985](https://github.com/trycua/cua/issues/3985) reports that a single
helper capture call on GNOME Shell 50.1 fails and takes gnome-shell down,
restarting the whole session, and
[#5416](https://github.com/trycua/cua/issues/5416) ties the helper's presence to
crashes around Xwayland startup. Until a validated safe capture path exists, the
helper refuses capture rather than risk the session. There is no bypass and no
environment switch.

Everything else keeps working on GNOME 50: `GetRects` geometry, `Activate`,
`Move`, and the full agent-cursor overlay (semantic states, path, float, halo,
and chips). GNOME 45–49 are unchanged, including capture.

One driver-side consequence: with this helper enabled on GNOME 50,
`cua-driver` never calls the helper's capture methods there. Display capture
goes through xdg-desktop-portal Screenshot (one consent prompt per session),
and window capture crops that display screenshot to the helper's attested
`GetRects` geometry. Only a visible, non-minimized, topmost window whose
frame lies fully inside the captured desktop can be captured; a covered,
minimized, or off-screen target fails closed with
`surface_identity_unproven`. Recovery is to activate the window with
`bring_to_front`, verify the fresh `GetRects` geometry, and retry — the
driver never raises a window on its own. This keeps the helper's capture
refusal intact: Mutter's offscreen and stage-content capture paths have
documented compositor-crash risks — Mutter
[#5278](https://gitlab.gnome.org/GNOME/mutter/-/issues/5278): NULL shaped
texture in offscreen capture, and cua
[#3985](https://github.com/trycua/cua/issues/3985)/[#5416](https://github.com/trycua/cua/issues/5416):
stage-capture crashes around Xwayland windows and the cursor sprite. Geometry,
activation, move, and cursor are unaffected. GNOME 45-49 keeps helper-first
capture unchanged.

Helpers v13 and earlier refuse to enable on GNOME 50, so only v14 loads there.
If the helper is missing or out of date on GNOME 50, re-run the installer and
log out/in so v14 loads.

To disable the helper, run `gnome-extensions disable winrects@cua`. To remove
it, run `gnome-extensions uninstall winrects@cua` or delete
`~/.local/share/gnome-shell/extensions/winrects@cua`. Replacing files does not
unload an already-active extension; log out and back in after enabling,
disabling, or removing it.

## Install

```
~/.cua-driver/packages/current/wayland-helper/install.sh
# From a source checkout, use ./install.sh in this directory.
# then log out/in once (GNOME loads extensions only at session startup)
gnome-extensions info winrects@cua
```

On GNOME 45–50, expect State: ACTIVE. On GNOME 51 and newer, expect
OUT OF DATE or ERROR instead.

cua-driver auto-detects it at runtime (`wayland::shell_helper`). AX operations
still work when it is absent, but pixel geometry, the Shell cursor, and safe
foreground portal input are unavailable. cua-driver refuses focus-bound input
instead of injecting into an unverified target.

cua-driver captures GNOME windows only through `CaptureWindow` (helper API 9
or newer); it never crops the stage, which would show whatever covers the
window. If the helper refuses a window, or the loaded helper is older than
API 9 or does not report its version, `get_window_state` keeps the
accessibility tree and returns `screenshot_error.code`
`surface_identity_unproven` with no image. For an older helper, the reason
names the API it reports and says to re-run the installer, then log out and
back in so GNOME Shell loads the new helper.

The semantic cursor requires helper v8. When an older helper is still loaded,
cua-driver does not draw its legacy cursor. Re-run the helper installer, then
reload the GNOME session so the new compositor-owned artwork becomes active.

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
| 14      | GNOME 50 support; capture fails closed with `CaptureFailed` there  |

Cua Driver 0.34 and earlier bundle v8 or older, and their installers overwrite
an installed helper unconditionally. Running one of those installers after an app
installed v10 downgrades the helper until the newer app reinstalls it.

## Other compositors

wlroots compositors such as Sway and labwc do not need it: cua-driver uses
foreign-toplevel activation, virtual-pointer input, and layer-shell there.

KDE Plasma Wayland uses the separate Cua KWin helper instead
(`../kwin-target-helper`): its input gate binds RemoteDesktop/libei input to
one window inside KWin. Portal reachability alone is insufficient because that
input is global to the compositor focus.

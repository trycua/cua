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
  and buffer origins separate accounts for GTK client-side shadows. `popup`
  (API 14) marks the menus, combo lists and tooltips Mutter lists next to an
  app's real windows, so an open menu does not look like a second window.
- `GetKeyboard() -> json` (API 14): the active layout's index in the keymap,
  Caps Lock, Num Lock, and whether another modifier is held. Mutter 46 does not
  tell a libei client any of it, and GNOME Shell always adds the locale's layout
  to the keymap, so without this foreground `type_text` cannot know what a key
  would type and refuses. `layout` is null when an XKB option lets a key switch
  layouts behind the Shell's back.
- `Activate(id) -> bool`: activate one Shell stable-sequence window and report
  whether the request was accepted. API 16 hardens activation for GNOME 50 by
  dismissing the Shell overview when open, unminimizing minimized targets,
  activating through `Main.activateWindow` with bounded retries (up to
  4 × 40 ms), and cancelling pending timers cleanly on extension teardown.
  cua-driver still verifies focus through a second `GetRects` snapshot before
  sending focus-bound portal/libei input, preventing input from leaking into
  whichever application happened to be focused.
- `Move(id,x,y) -> bool` (API 13): place a window on the screen, which a
  Wayland client cannot ask for itself. `x`/`y` are the frame top-left corner in
  stage pixels, the same space `GetRects` reports; the id is the same stable
  sequence `Activate` takes. A maximized window is unmaximized first, because
  Mutter ignores a geometry request while maximized. The call answers whether
  the request was accepted, not where the window landed: read a fresh
  `GetRects` afterwards, the same accepted-then-verify contract `Activate`
  already uses. Refused (with `false`) for a fullscreen window, for a window
  that does not allow moving, and for an id that is no longer mapped.
- `MoveResize(id,pid,x,y,width,height) -> json` (API 15): move and resize a
  top-level window frame in stage pixels (`{ok: true, id, x, y, w, h}` or
  `{ok: false, error, message}`). Atomically verifies `window.get_pid() === pid`
  when `pid > 0` (`owner_mismatch`), checks `allows_resize()` / `allows_move()`
  before unmaximizing, refuses fullscreen/minimized/unmovable/non-resizable
  targets with an explicit error code, and pairs with `cua-driver`'s post-write
  `GetRects` `FrameReadback` loop so a Wayland client that ignores
  `xdg_toplevel.configure` is reported honestly as a no-op or partial frame
  rather than unverified success.
- `Capture() -> png_base64`: capture the compositor stage through Shell's
  screenshot API. cua-driver crops it with the same authoritative geometry.
- `MoveCursor(x,y)` / `ClickPulse(x,y)` / `HideCursor()`: position and hide
  the agent cursor as a Clutter actor on the compositor stage.
- `SetCursorState(action,delivery,target,active)`: render the same 12 semantic
  action states as drivers before the single built-in cursor. Current drivers do
  not call it. This contract requires helper v8.
- `SetCursorColor(fill_color)`: apply the stable per-session fill selected by
  cua-driver. The helper validates the `#RRGGBB` value, updates the matching
  glow, and keeps a white pointer outline.
- `PlayCursorPath(track_json)` (API 11): play one glide as poses
  (`[t, x, y, float_dx, float_dy, rotation]` samples, the arrival time and
  the float clock `[phase, hold, from]` at the last sample), so the cursor
  follows the same path as on every other desktop. The helper interpolates the
  samples and plans nothing itself. A single sample is a snap. Current drivers
  send a zero float and rotation; older ones made the cursor sway and turn.
- `SetCursorLook(look_json)` (API 11): the float (loop length, sway, bob,
  lift, tilt and the rest envelope) and the halo glow (colour, radius, peak
  opacity, gradient stops, body offset). Current drivers send `null` for both,
  so the cursor rests still. Until a driver sends a look, the helper keeps its
  older glow. Both methods validate every field and ignore malformed input.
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

It runs in the shell's privileged context, so **no xdg-desktop-portal grant** is
needed (unlike libei/RemoteDesktop).

## GNOME Shell compatibility

GNOME 45–50 are supported (API 16). GNOME 51 and newer are refused until
qualified for session safety. Without the helper, window geometry, capture,
activation, and the agent cursor are unavailable.

GNOME 50 was previously refused as containment (#5416) after session-ending
crashes triggered by older helpers that copied the real cursor sprite during
stage capture. Cursor-free stage capture (`shooter.screenshot(false, stream)`,
#2226), `MoveResize` (API 15), and hardened `Activate` (API 16) are now
enabled on GNOME 50, while GNOME 51 and newer remain guarded until qualified.

Existing v8/v10 users on GNOME 50 must upgrade to the current v16 helper
(`install.sh --force`, then log out and back in) so cursor-free stage capture
and the GNOME 51+ guard are loaded; replacing files on disk does not unload an
already-active extension.

API 11 adds `PlayCursorPath` and `SetCursorLook`, API 13 adds `Move`, API 14
adds `GetKeyboard` and the `popup` flag, API 15 adds `MoveResize`, and API 16
enables GNOME 50 support and hardens `Activate`; all keep the unqualified-major
version guard (`>= 51` in API 16, `>= 50` in API 11–15). T3 Code's v10 does
not have this safety guard. Both installers overwrite an installed helper of
the same version, so whichever app installed last determines whether the guard
is present.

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
| 11      | `PlayCursorPath(track_json)`, `SetCursorLook(look_json)`           |
| 13      | `Move(id,x,y)`                                                     |
| 14      | `GetKeyboard()`, `popup` flag in `GetRects()`                      |
| 15      | `MoveResize(id,pid,x,y,width,height)`                              |
| 16      | GNOME Shell 50 support, hardened `Activate(id)`                    |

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

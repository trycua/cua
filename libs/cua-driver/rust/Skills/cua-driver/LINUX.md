# cua-driver: Linux

Start with `cua-driver doctor` in the graphical user's session. X11,
XWayland, and native Wayland expose different capture and input facilities;
successful discovery does not prove either input delivery or window capture.
Use [WORKFLOW.md](WORKFLOW.md) for exact targets and verification and
[RUNTIME.md](RUNTIME.md) for transport and permission ownership.

On X11, `set_window_frame({pid, window_id, x, y, width, height})` sends an
EWMH window-manager request and confirms it against `list_windows` geometry.
Wayland has no portable protocol for setting another application's top-level
geometry, so this tool refuses there unless a future compositor-owned adapter
can provide exact targeting and readback.

AT-SPI is talked to natively over D-Bus (the `atspi`/zbus crate): no
`pyatspi` or GObject-introspection typelibs are required at runtime.

## Delivery

Background window input must not activate or raise the target. AT-SPI actions
can reach semantic controls without raw pointer delivery; X11 pixel dispatch
can use AT-SPI hit-testing or a virtual-pointer route. Do not assume all input
uses XSendEvent or that every toolkit accepts it. Inspect the result's public
route and independently verify the application.

`delivery_mode:"foreground"` is a user-visible takeover. Never select it automatically.
Use explicitly authorized `delivery_mode:"foreground"` only after evidence
that the chosen background route is unavailable or ineffective. Target-specific
activation and restoration depend on the compositor adapter. If activation
cannot be proven, accept the refusal instead of sending keys to whatever is focused.

The overlay is separate from the physical pointer; cursor-bearing and
keyboard actions re-show it automatically. Distinct overlays do not isolate
desktop input. Keep one controller for a global-input workflow.

## Capture recovery

`get_window_state` requests both AT-SPI and a window screenshot by default.
A valid image is not guaranteed. If `screenshot_error.code` is
`surface_identity_unproven`, the driver cannot attest that output pixels
belong to the requested surface. Preserve that distinction from an empty or
untrusted accessibility tree. Never crop a desktop image and label it an
attested window capture.

1. Read any returned tree and `degraded_reason`; semantic interaction may still
   be possible without pixels.
2. Wait for a valid window image before retrying a window-pixel action.
   Guessed bounds and longer timeouts cannot establish surface identity.
3. If the task permits full-display capture and visible desktop control,
   explain the broader scope and obtain authorization if not already given.
   Use `get_desktop_state`, then
   `target:{"kind":"desktop","display_id":"primary"}` on input, and verify
   through another desktop snapshot. See [the desktop loop](WORKFLOW.md#desktop-loop).
4. If desktop scope is not admitted, report the limitation and stop that route.

A capture request may be waiting for an OS/portal permission dialog. Inspect
window discovery for a pending prompt, or ask the user to check the desktop.
Let the user approve or deny it. Do not repeatedly start captures, automate
approval, or change security settings as a workaround. After approval, take a
fresh capture and verify its dimensions/content before continuing. A timeout
alone does not prove which permission or backend failed.

Supporting smoke evidence: Driver 0.23.2 on KDE/KWin Wayland opened an Electron
music app, searched, selected an album track, and showed playback through this
desktop route after user screenshot approval. The window route returned
`surface_identity_unproven`; desktop actions returned `global_input` and
`unverifiable`, so screenshots and user confirmation established the result.
This is not certification of background targeting, other compositors, or video.

## X11 observation and input details

**What is open over the window.** `get_window_state` lists the pid's transient
dialogs (`dialogs: [{window_id, title, transient_for, modal, bounds}]`) and
override-redirect popups (`popups: [...]`) that are mapped, with a `follow_up`
sentence naming the call that targets each one
(`get_window_state(pid, window_id=<that id>)`). When one overlaps the window
the screenshot is taken from the screen (`screenshot_composited:true`) so the
menu or dialog is visible; the window's own drawable never shows them. The
payload states its frame (`coordinate_frame:"window"`, plus `frame_note` with `verbose:true`): `x`/`y`
of the pointer tools are pixels of THIS screenshot. Closed menus are listed
with a `description` ("closed menu with N items…") and are not walked;
click the menu (a real press) and read the popup by its window_id.
`press_key` that map a new top-level report it as `window_opened`
with `window_change` evidence. Action results carry the same text as
`summary` inside `structuredContent`, for clients that only show that.

**Screenshot scale.** The window screenshot is delivered at or below 1.15
megapixels (long edge ≤ `max_image_dimension`, 1568 by default): larger
images are downsized before a model reads them, and its pixel coordinates
would then be uniformly short. Pointer `x`/`y` and each element's
`screenshot_frame` are pixels of the delivered image (the element's `frame`
stays in screen coordinates, as on every platform); `frame_scale` < 1 and
`screenshot_original_width` report the downsizing, and the driver scales your
pixels back to the window.
An explicit per-call `max_image_dimension` (0 = native) replaces this cap.

**Budget the pixels before you aim.** The cap is a pixel budget, so on a
high-resolution window the delivered image is a small fraction of native and
fine controls stop being readable. Measured on a 3840x2342 window: `frame_scale`
0.357, so a 24px toolbar icon arrives at ~8.6px and a 1px border at ~0.36px:
sub-pixel for any reader, sighted or not. Check `frame_scale` in the
`get_window_state` payload and request `max_image_dimension:0`
for a native-size screenshot if a control is too small. Use the coordinates
from the new screenshot.

**When the active model takes no images.** Some clients drop image content
entirely, so `get_window_state` returns an image the reader never sees.
The loop still closes for most questions, and none of this needs a vision model:
`verify_state` proves state and returns a real `satisfied` / `unsatisfied` /
`unknown` verdict; an out-of-band read such as
`xprop -root _NET_ACTIVE_WINDOW` proves which window holds focus; and scanning the
written capture for colour transitions (PIL or equivalent) proves coarse layout.
What none of them prove is that a specific small control was activated. For that
use an app that exposes a usable accessibility tree.

**Windows without `_NET_WM_PID`.** Tk, many Java/AWT builds, Wine, and legacy
Xlib/Xt clients do not publish `_NET_WM_PID`. On X11, `list_windows` then asks
the X server's X-Resource extension (XRes 1.2 `LocalClientPID`) which local
process created the window, so these windows still carry a `pid` and accept
`get_window_state` / `click` by `pid` + `window_id`. The driver never guesses:
`pid` stays `null` when XRes is missing or older than 1.2, when the client
is remote (TCP, or SSH-forwarded with a `WM_CLIENT_MACHINE` naming another
host), or when the X server cannot report the driver's own PID correctly
(remote `DISPLAY`, container PID namespace). A `pid: null` window can only be
reached through desktop scope. An SSH-forwarded client that publishes
neither `_NET_WM_PID` nor `WM_CLIENT_MACHINE` is attributed to the local
`ssh` process, because that is the socket peer the server sees.

**Keys while the app's own popup is open.** A Qt combo list / completer or a
GTK/VCL menu holds a keyboard grab that makes the X server drop keys from the
virtual keyboard. `press_key` / `type_text` / `set_value` then go
through the core keyboard (`path: "xtest_core_grab"`, the result names the
popup and states that the core focus and active window were verified
unchanged), or, when another application holds the core focus, are refused
with `code: "popup_keyboard_grab"` and a hint: dismiss the popup (click
outside it, or click one of its rows by element_token after
`get_window_state(pid, window_id=<popup>)`) and retry. Typing an absolute path
into a Qt file dialog opens its completer after the first `/`; prefer
`set_value` on the "File name" field, which writes the path in one go.

**Popup walks, labels, descriptions.** `get_window_state(pid, window_id=<popup>)`
returns the popup's own rows (list / tree / menu items), never the main
window's menubar. Elements carry `description` when the toolkit publishes one
(Qt keeps a button's tooltip there: `push button "" (description "Pause")`;
`label` falls back to it). A control's `label` is never its value: a spin
button or slider nobody names is `unlabelled: true` with its place in
`description` (`unlabelled spin button; 3rd of 4 spin buttons in this panel`,
in visual order). `parent_index` is the nearest indexed real ancestor.

**Grid presses.** After a click that lands on a table cell (LibreOffice Calc),
the result appends `focus: cell D2` (`focused_cell`, evidence) read from the
focus log, so a one-row miss is visible before you type.

**Multi-click.** `click` takes `count: 2` (double) or `count: 3` (triple, a
line/paragraph selection in editors) as one press train with real double-click
cadence in both delivery modes; there is no `triple_click` tool.

**Typing throughput.** Key-event typing (XTest in foreground, the virtual
keyboard in background) runs at roughly 45-60 characters per second, so a
1,300-character script takes about 30 s: scale a client-side `type_text`
deadline with the text length instead of using a flat one (0.04 s per
character leaves margin over those rates). A terminal can still be echoing when the call returns; read the
result again before retyping text that looks truncated.

**Cross-application drops.** A pointer action whose point lies over another
application's window (a drag dropped onto VLC) reports that window's title
change and the windows its pid opened as `foreign_window` / `window_change`
evidence; the focus guard alone only watches the target pid.

**Master pairs.** Background pointer and key input takes an XInput2 master
pair (a pointer and a keyboard) for its session. By default the pairs are
pooled: when a session ends or stays idle, its pair is parked and kept for the
X server's lifetime, because removing a master device crashes every running
Qt 6.5+ client (QTBUG-146876, #7325). With `CUA_DRIVER_RS_REMOVE_MPX_MASTERS=1`
in the environment of `cua-driver serve`, the pairs this driver takes are
removed when released, never pooled: each session adds a fresh pair, the pair
is removed when the session ends or stays idle (after a popup its click opened
has closed), and startup removes the pairs left by a driver that is gone. Only
the value `1` turns it on, and it is read once per process; a daemon started
without it keeps the pooling. Choose it when a master keyboard left on the
server costs more than the Qt crash: Chrome on X11 drops core keyboard input,
the user's typing included, while an extra master keyboard exists. The flag
does not shorten that time: a session's pair, and with it the Chrome loss,
exists for the session's whole life, so a client that ends its input session
right after each action keeps it short, and one that leaves sessions open keeps
the pair up to the 30-minute idle timeout. That timeout also removes a pair
whose click opened a popup that is still mapped, as before #7358.

## Hover in the background (X11)

`click` with `button:"none"` with `target:{kind:"window", pid, window_id}` and x,y in window
screenshot pixels hovers the app through a **second XInput2 master pointer** of
Cua's own (no uinput device is needed; verified on Xvfb + xfwm4).
The user's core pointer, its position, the keyboard focus and the stacking
order do not change; GTK shows its tooltip, hover-only controls appear.

The call is **atomic**: it moves the hover pointer, waits `dwell_ms` (default
900 ms; it returns early once a tooltip has appeared and painted) and returns
what the hover caused, in the reply text (the action contract's `summary`):
the tooltip text when AT-SPI exposes it (GTK3 does not publish its tooltip window, so read the attached pixels), the new popups (a PNG crop of each is
attached), the share of pixels that changed around the point, and whether the
user's pointer or focus moved. The user
may move their own pointer at any time, so no later call may rely on where a
pointer was left: a click after a hover carries its own target (an
`element_token` or x/y). Hover-revealed controls stay revealed while the hover
pointer rests on them, so read them with `get_window_state` right away.

`get_window_state` rows end with `@(cx,cy) WxH` (centre and size in window
screenshot pixels, the x,y that `click` takes), so a
text-only model can aim a hover from the text alone.

The hover pointer rests where it was put until the next hover or the end of
the session (`end_session`, or 30 minutes idle), because moving it away would
hide the controls it revealed. A window opened later at the same place starts
out hovered; hover somewhere inert, or end the session, to release it.

Limits, stated rather than papered over:

| Surface | Background hover |
|---|---|
| X11 / XWayland client, XFCE or any EWMH WM | yes (second master pointer); refuses `target_occluded` / `point_outside_window` before sending anything |
| X11, `click {button:"none", scope:"desktop", x, y, dwell_ms}` | warps the user's REAL pointer with XTEST (desktop screenshot pixels), waits and returns the same observation; the way to see a GTK3 tooltip |
| X11 tooltips in the background | **not shown for GTK3**: the second pointer's enter/leave/motion reach the app (`query-tooltip` fires, hover styles and hover-only controls react) but GTK3 displays a tooltip only for the user's own pointer. The reply says `[code hover_tooltip_not_shown]`; repeat as `click {button:"none", scope:"desktop", x, y, dwell_ms}` to read it (moves the user's pointer for `dwell_ms`; explicit user authorization applies). Qt and others not verified |
| XWayland clients under a compositor | not verified: XWayland masters are driven by the compositor, so `XIWarpPointer` on an added master may not move; treat as `hover_unavailable` unless the reply says `hover_delivered` |
| Native Wayland windows | no per-window hover without moving the compositor's pointer: the reply has `hover_delivered:false`, `code:"hover_unavailable"`; only the drawn agent cursor moved |
| Chromium/Electron, Qt, an app holding a pointer grab (open menu) | not verified yet; read the reply's `popups`/`region_changed_pct` and fall back to [page hover](BROWSER.md) for web content |

## Native application menus

Use `invoke_menu({pid, window_id, path:[...]})` for a known GTK/Qt application
menu command. Background delivery looks for the command in the closed menu
and calls its AT-SPI action directly. If opening a menu would be necessary,
the driver refuses because a popup can grab the keyboard and pointer.
Foreground delivery can activate the target and expand menus. Verify the
result from fresh state.

A Qt toolbar button that only advertises `ShowMenu` and `SetFocus` offers
no direct press. In Dolphin, use `path:["View","Close Right View"]` with
`invoke_menu` to close the right pane of a split view. Use the exact labels
in the application's language.

On Wayland, a process can register several accessibility trees. For example,
Ardia exposes window controls through AccessKit and page content through
Chromium. Keep the exact `window_id` from `list_windows` with the PID. If a
read cannot tell which tree belongs to that window, avoid acting until a fresh
read identifies it.

## AT-SPI needs the session bus (headless / containers / `runuser`)

AT-SPI (the accessibility tree behind `get_window_state`, `element_token`
clicks, and focus-free `type_text`) lives **entirely on the desktop
session's D-Bus**. cua-driver reaches it via `DBUS_SESSION_BUS_ADDRESS`. When
the daemon is started _inside_ a normal desktop login that variable is already
exported and everything works. When it is started **outside** the session
(a container entrypoint, a headless box, `runuser`/`su` into the desktop user,
a systemd _system_ unit, or a VNC session running its own ad-hoc bus), the
variable is unset, the AT-SPI registry walk comes back empty, and
`get_window_state` reports **every** window as having no elements.

cua-driver now **auto-discovers the session bus at startup** (mirroring the
`XAUTHORITY` recovery): if `DBUS_SESSION_BUS_ADDRESS` is unset it adopts
`/run/user/<uid>/bus`, or reads the address out of a running desktop-session
process's `/proc/<pid>/environ` (`xfce4-session`, `gnome-session`, …). So the
common headless cases now "just work". The two things that still must be true:

1. **An accessibility bus must be running** in that session, and
   **`toolkit-accessibility` must be on**: cua-driver advertises a screen
   reader at startup to flip it, but a session with no a11y bus at all
   (`/usr/libexec/at-spi-bus-launcher`) can't expose a tree. `cua-driver
doctor` now probes `org.a11y.Bus` for real (not just "is there a bus?")
   and tells you which of the two is missing.
2. The daemon must run **as the desktop user** (so it can read that user's
   session-process environ and the `/run/user/<uid>/bus` socket). Running the
   daemon as root against a user session is the Linux analogue of the Windows
   "Session 0" isolation problem.

`get_window_state` returns one compact markdown tree capped at 250 actionable
nodes by default (`full_output:true` restores 5 000 nodes and both forms), and
`since:<snapshot_id>` returns only added/changed/removed rows. The focused
element is not reported on Linux yet, so an unchanged read says only
`no change since …`.

An empty AT-SPI walk is now surfaced honestly: `get_window_state` sets
`degraded: true` + a `degraded_reason` (instead of a bare `elements: []`) so a
caller can tell "this window genuinely has no controls" apart from "the a11y
bridge isn't up / the daemon isn't on the session bus".

## The validated modality matrix (X11 / XFCE)

Each input rung and its stable public route:

| Modality                        | `delivery_mode`           | `route`                                                              | Postcondition proof                                      |
| ------------------------------- | ------------------------- | -------------------------------------------------------------------- | -------------------------------------------------------- |
| Element click (`element_token`) | `background`              | `accessibility`                                                      | Use `verify_state`; invocation alone is not confirmation |
| **element px action (x,y)**     | `background`              | `accessibility` when AT-SPI-at-point lands, otherwise `global_input` | Use `verify_state` or multimodal reading                 |
| Pixel (px) click, escalated     | `foreground`              | `global_input`                                                       | Use `verify_state` or multimodal reading                 |
| `type_text` into editable       | `background`              | `accessibility`                                                      | `confirmed` only with `value_readback` evidence          |
| `type_text`, non-editable focus | `background`/`foreground` | `synthetic_events` or `global_input`                                 | Use `verify_state` or multimodal reading                 |

**A background element px action does land on X11**: for an AX-exposing app it
takes the focus-free AT-SPI `do_action`-at-point path (`x11_atspi`), exactly
like the macOS/Windows background pixel click. It falls to the MPX
virtual-pointer path (`x11_pixel`) only for non-AX surfaces, **and that path
needs a real Xorg + `/dev/uinput`**: under Xvnc / minimal containers without
uinput, escalate to `delivery_mode:"foreground"`. The AT-SPI path only fires
a control under the point: when the hit test finds nothing deeper than the
application's own frame or window (Chromium page content before its AT-SPI
tree is populated), no action is fired. Chromium/Electron targets without a
real focus-free pointer return `background_unavailable` before the capture is
consumed, so retry the same capture-bound click with
`delivery_mode:"foreground"` when foreground input is authorized. (`type_text` in the
`background` rung is focus-dependent for non-editable widgets; that's the one
genuine background limitation, and `foreground` is the documented escalation.)

## Wayland

Set `CUA_DRIVER_RS_ENABLE_WAYLAND=1` to enable native Wayland support. It
must be in the daemon's own environment: an export in an interactive shell
does not reach a daemon that a user service started. The driver has no
compositor-specific adapters. It uses three backends:

- **Standard protocols.** Windows come from `ext-foreign-toplevel-list` or wlr
  foreign-toplevel, one window's own pixels from `ext-image-copy-capture`,
  whole displays from wlr or ext screencopy, and foreground input from the wlr
  virtual pointer and `zwp_virtual_keyboard`. Sway and other wlroots
  compositors offer most of these.
- **Desktop portal.** Where the compositor offers no virtual pointer or
  screencopy (GNOME, KDE), pointer and keyboard input goes through the
  RemoteDesktop portal and libei, and `get_desktop_state` through the
  Screenshot portal. The user grants each once. Portal input follows the focus
  and cannot name a window, so use desktop scope with it.
- **`cua-compositor`.** An optional nested session for controlled automation,
  enabled explicitly. No desktop session ever switches into it.

What the compositor does not offer refuses before any input or capture:

- Window capture needs `ext-image-copy-capture` with per-window sources.
  Without it `get_window_state` returns the tree and
  `surface_identity_unproven`. The driver never returns a crop of the screen
  as a window image; use `get_desktop_state`.
- Foreground keyboard input at a window needs wlr foreign-toplevel activation.
  GNOME and KDE do not offer it, so `bring_to_front` and foreground input at a
  window refuse there with `foreground_unavailable`. Use AT-SPI actions, or
  desktop-scope input after the user has put the window in front.
- Standard Wayland does not report where a window is. A foreground click, drag
  or element scroll that needs the pointer inside a window refuses with
  `window_position_unproven`, unless the window covers the only output or is an
  XWayland one. Use an element action, or take the coordinates from
  `get_desktop_state` and act at desktop scope.

**Desktop `type_text` gives the exact text or a refusal.** A refused text sends
no key at all and returns `code: "foreground_unavailable"`, `effect: "none"` and
a detail ending in `nothing was typed`, on every backend.
Enter such text with `set_value`, or `clipboard_write` and then `press_key({key:"v",modifiers:["ctrl"]})`.

- On libei, keys follow the active layout and the lock keys, as the compositor
  reports them over libei (KWin 6.8 or later, and Mutter). When nothing has been
  reported yet, the driver taps Shift once before its first text, because KWin
  6.8 reports only changes. Before KWin 6.8 there is no such report, so text
  with line breaks and text for an X11 app are refused.
- Also refused: a character the active layout has only behind Ctrl, Alt or Super
  or on a key apps drop, while a modifier key is held or latched, and any control
  character except a line feed, carriage return or tab. A carriage return and
  line feed pair is one press of Return.
- On KWin, a line with no line break goes through `ei_text`, which types
  characters the layout lacks, unless an X11 app has or may have focus: X11 apps
  lose those characters, so that text goes as keys or is refused. A compositor
  with `ei_text` and no keyboard types a line only when no X11 app may have
  focus, and refuses line breaks. If the driver
  can't tell, because the X server doesn't answer within 250 ms or `DISPLAY` is
  unset while an X socket exists, it treats an X11 app as focused.
- A long text waits as long as it keeps moving. Text with line breaks that needs
  `ei_text` takes about 100 ms per line. If EIS stops acknowledging for 5 s, the
  error says how far the text got, so read the field before retrying.

Sway recording works through the wlroots recorder path and is exercised by the
canonical harness runner. Compositors that expose no wlr-screencopy protocol,
including GNOME and KDE, record through the xdg-desktop-portal ScreenCast: the
first `start_recording` with `record_video:true` opens the desktop's screen
share dialog, the granted monitor is remembered through a restore token, and
frames are encoded with ffmpeg. That route exists only in builds with the
`portal-capture` feature (the Nix package); other builds report the missing
feature in `last_error` instead of failing silently. It also needs the
PipeWire client library (`libpipewire-0.3-0` on Debian and Ubuntu), which the
driver loads only when that recording starts; without it, that recording
reports the missing library and every other tool works. Portal-backed GNOME
recording is still an evidence gap. Capture and recording availability
therefore depend on the compositor, build features, and portal grant.

Standard Wayland has no general client protocol for raw input to an arbitrary
occluded surface. Background AX actions can still deliver through AT-SPI, and
a PX left click can deliver when hit-testing resolves to an actionable AT-SPI
control. Other focus-bound background pointer and keyboard shapes return an
exact `background_unavailable` result. They do not report success after a
silent drop.

Outside the nested `cua-compositor`, raw Wayland input requires explicitly
authorized `delivery_mode:"foreground"`. The driver activates the selected
target and confirms it has the focus before dispatch. If the compositor offers
no protocol for that, the call refuses before sending input. Reconstructing coordinates alone does not make
raw background PX possible on a standard compositor.

### GNOME shell prompts

Polkit authentication and keyring prompts are drawn by GNOME Shell, not by an
application window, so `list_windows` does not include them. While one is open,
its input grab blocks ordinary pointer and keyboard delivery to application
windows; it does not prove that an AT-SPI action had no effect. When
full-display capture is authorized, find the prompt with `get_desktop_state`
(pass `screenshot_out_file` to write the PNG to disk). Leave the prompt to the
user or trusted host under the [permission-prompt rule](SKILL.md#rules).

## Quick triage

If a tool call surprises you on Linux:

1. `cua-driver doctor`: reports the display server (X11 / Wayland),
   **whether `org.a11y.Bus` actually answers on the session bus** (not just
   "is there a bus"), the discovered `DBUS_SESSION_BUS_ADDRESS`, and
   `ffmpeg` availability (for recording).
2. Check `XDG_SESSION_TYPE`: X11 still has toolkit-specific delivery limits; `wayland`
   needs `CUA_DRIVER_RS_ENABLE_WAYLAND=1` for the native backend,
   else XWayland.
3. **Empty AT-SPI tree** (`get_window_state` returns `degraded:true`): in
   order of likelihood: (a) the daemon isn't on the desktop session bus
   (headless / container / `runuser` / root-against-user-session; see
   _AT-SPI needs the session bus_ above; doctor will say
   `DBUS_SESSION_BUS_ADDRESS unset`); (b) the a11y bridge is off
   (`gsettings set org.gnome.desktop.interface toolkit-accessibility true`);
   (c) GTK4 / Qt6 / Chromium populate lazily: re-snapshot after an
   interaction or an AX-enable settle.
4. **`input_busy` saying a previous call's input is still finishing**: an
   earlier call timed out or was cancelled, and its worker still holds the
   desktop. Once a call is over, its worker sends no further XTest or
   virtual-device input; what can still run is cleanup (releasing a held
   button or key, giving focus back) and a `wtype` child already started,
   which keeps typing until it exits. The 12 s bound counts from when that
   call ended, not from when the next action arrives: a desktop action that
   finds the worker stale for 12 s or more refuses at once, before sending
   anything, and one that arrives sooner waits only for the rest of it.
   Retry once the worker has stopped. A worker that never stops, such as
   one blocked on a compositor or X server that stopped answering, keeps
   every later desktop action refusing until the driver restarts. The
   refusal's `lane` says which kind it is: `{"kind": "desktop"}` here, and
   `{"kind": "pid", "pid": N}` when text input to that process is already
   running.

## Forbidden vectors

Same idea as macOS / Windows: don't shell out to anything that
foregrounds a target:

- `wmctrl -a <window>` / `wmctrl -R <window>`: activates / raises.
- `xdotool windowactivate <wid>`: activates.
- `xdotool key --window <wid> alt+Tab`: focus churn.

Prefer cua-driver tools with an explicit `window_id`. When in doubt,
ask the user.

## What to expect

| Environment | Expect | Main limits |
| --- | --- | --- |
| X11/Openbox | AT-SPI trees and actions, foreground pointer and keyboard input, window and desktop capture, and video | Raw background delivery remains toolkit-specific; unsupported shapes refuse |
| Sway and other wlroots compositors | AT-SPI, native discovery, full-display capture, foreground input, semantic background actions, and video | Raw background pointer and keyboard input remains focus-bound; window capture needs a release with `ext-image-copy-capture` window sources |
| niri, Hyprland | AT-SPI and whichever standard protocols the release offers | No driver adapter for either: window positions, layouts and seats of their own are not read. Not tested since the driver moved to standard protocols |
| GNOME/Mutter, KDE/KWin | AT-SPI, and desktop-scope capture and input through the portal once granted | No window capture, `bring_to_front` or foreground input at a window; video needs a `portal-capture` build and a portal monitor grant |
| Nested `cua-compositor` | Versioned direct per-surface input and capture | Experimental; do not infer standard-Wayland support |

See [WORKFLOW.md](WORKFLOW.md) for exact targeting and verification and `RECORDING.md` for session
recording.

# cua-driver: Linux

Start inside the graphical user's session. Run `cua-driver doctor --json`
and `cua-driver manifest` with the same environment as the runtime. If the
agent connects to a daemon, also call `check_permissions` there. A successful
list does not establish either input delivery or window capture.
Use [WORKFLOW.md](WORKFLOW.md) for exact targets and verification and
[RUNTIME.md](RUNTIME.md) for transport and permission ownership.

On Wayland the default is XWayland. An `inventory.reason` of `xwayland_only`
means native apps can be missing. Set `CUA_DRIVER_RS_ENABLE_WAYLAND=1` on
the server, standalone MCP process or SDK host **before** it starts. Keep
WinRects disabled on GNOME Shell 50+.

Use `set_window_frame({pid, window_id, x, y, width, height})` in the layout
coordinates reported by `list_windows`. X11 and XWayland use the window
manager. GNOME WinRects API 13+ can move at unchanged size. Sway, Hyprland
and niri support moving and resizing eligible floating windows. Tiled windows
and unsupported compositors refuse. Read back the resulting frame before
using coordinates, especially when the manager constrains the request.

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

Native Wayland accepts unmodified left, right and middle clicks through
supported pointer routes. Only a plain single left click can take the
accessible-action shortcut. `double_click` and `right_click` follow the same
target checks as `click`. A foreground single click, key, text or menu
invocation attempts focus restoration. A right click or `set_value` can
leave the target focused. Double clicks, drags and scrolls generally leave
focus on native Wayland except on niri. The Hyprland plugin's explicit
foreground path changes primary focus and can move the pointer.

For `mouse_button_down`, `mouse_drag` and `mouse_button_up` keep the same
session and target. X11 uses background events. Native Wayland needs a
persistent wlr virtual pointer and can move the shared pointer. Use it only
with permission for visible control. `parallel_mouse_drag` requires X11
MPX/XI2 or the private `cua-compositor` inject socket.

The overlay is separate from the physical pointer; cursor-bearing and
keyboard actions re-show it automatically. Distinct overlays do not isolate
desktop input. Keep one controller for a global-input workflow.

## Capture recovery

`get_window_state` requests both AT-SPI and a window screenshot by default.
Check `geometry_status` for placement, `capture_provenance.scope` for
`exact_window` or `verified_crop` and `frame_suppressed_reason` for omitted
element geometry. `frame` is in desktop coordinates. `screenshot_frame`
and the click points printed beside the tree refer to the delivered image.
Use those pixels with the matching single-use `capture_id` where supported.
`(0, 0)` is the top left. After a display swap, rotation or scale change,
read a new frame even when its dimensions are unchanged.

For `window_occluded`, `window_spans_outputs` or `capture_scale_mismatch`,
refresh when the entire window is visible on one output. A minimized KWin
window returns `window_minimized`. If `screenshot_error.code` is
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
`press_key` / `hotkey` that map a new top-level report it as `window_opened`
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
`get_window_state` payload and, when a target is smaller than roughly 30px, frame
it with `zoom` before choosing a coordinate. Zooming a 196x728 window-px region
returned a 235x873 image (about 1.2x native), which restores a 24px icon to
~29px. `zoom` takes screenshot pixels and the follow-up action needs
`from_zoom: true`. It also requires a screenshot-owning snapshot from the same
session first, and refuses with `screenshot_context_missing` otherwise, so
`get_window_state` with a screenshot must precede the first `zoom`.

**When the active model takes no images.** Some clients drop image content
entirely, so `get_window_state` and `zoom` return an image the reader never sees.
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
virtual keyboard. `press_key` / `hotkey` / `type_text` / `set_value` then go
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

`move_cursor` with `target:{kind:"window", pid, window_id}` and x,y in window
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
screenshot pixels, the x,y that `click` and `move_cursor` take), so a
text-only model can aim a hover from the text alone.

The hover pointer rests where it was put until the next hover or the end of
the session (`end_session`, or 30 minutes idle), because moving it away would
hide the controls it revealed. A window opened later at the same place starts
out hovered; hover somewhere inert, or end the session, to release it.

Limits, stated rather than papered over:

| Surface | Background hover |
|---|---|
| X11 / XWayland client, XFCE or any EWMH WM | yes (second master pointer); refuses `target_occluded` / `point_outside_window` before sending anything |
| X11, `move_cursor {scope:"desktop", x, y, dwell_ms}` | warps the user's REAL pointer with XTEST (desktop screenshot pixels), waits and returns the same observation; the way to see a GTK3 tooltip |
| X11 tooltips in the background | **not shown for GTK3**: the second pointer's enter/leave/motion reach the app (`query-tooltip` fires, hover styles and hover-only controls react) but GTK3 displays a tooltip only for the user's own pointer. The reply says `[code hover_tooltip_not_shown]`; repeat as `move_cursor {scope:"desktop", x, y, dwell_ms}` to read it (moves the user's pointer for `dwell_ms`; explicit user authorization applies). Qt and others not verified |
| Hyprland with the Cua plugin | yes (agent seat), unchanged |
| XWayland clients under a compositor | not verified: XWayland masters are driven by the compositor, so `XIWarpPointer` on an added master may not move; treat as `hover_unavailable` unless the reply says `hover_delivered` |
| Other Wayland compositors (GNOME, KDE, niri, sway) | no per-window hover without moving the compositor's pointer: the reply has `hover_delivered:false`, `code:"hover_unavailable"`; only the drawn agent cursor moved |
| Chromium/Electron, Qt, an app holding a pointer grab (open menu) | not verified yet; read the reply's `popups`/`region_changed_pct` and fall back to `browser_pointer` hover for web content |

## Native application menus

Use `invoke_menu({pid, window_id, path:[...]})` for a known application
menu command. X11 background delivery can use an already exposed AT-SPI
action. It refuses a path that would need to open a menu and grab input.
**Native Wayland refuses both omitted and explicit background delivery**
with `background_unavailable` and `menu_open_grabs_keyboard` before activation.
With user authorization, `delivery_mode:"foreground"` can activate the exact
window and expand the path. The driver attempts to restore prior focus
without undoing an independent user focus change. Verify the command from
fresh state. Never repeat a command just because its acknowledgement was late.

A Qt toolbar button that only advertises `ShowMenu` and `SetFocus` offers
no direct press. In Dolphin, use `path:["View","Close Right View"]` with
`invoke_menu` to close the right pane of a split view. Use the exact labels
in the application's language.

On Wayland, a process can register several accessibility trees. For example,
Ardia exposes window controls through AccessKit and page content through
Chromium. Keep the exact `window_id` from `list_windows` with the PID and
refresh both after changing KWin capture. With capture enabled, matching
multiple trees to a KWin window requires an unambiguous caption match. If
that match is ambiguous, avoid acting until a fresh read identifies the window.

## Locate the accessibility bus in a headless session or container

The driver first tries a nonempty `AT_SPI_BUS_ADDRESS`. If that address
cannot be used it asks `org.a11y.Bus` on the desktop session bus. The same
resolver runs in `doctor`. A valid direct address can therefore work even
when a session-bus variable is absent. A worker launched through the embedded
allowlist needs the session bus because the direct address is not forwarded.

Run as the desktop user. A normal login exports `DBUS_SESSION_BUS_ADDRESS`.
If it is unset the driver can discover the user bus under `/run/user/<uid>`
or from a desktop-session process. In containers, VNC or `runuser` setups
check which bus actually hosts the applications. An accessibility bus must
be running, the toolkit must advertise accessible controls and the app must
have enabled its bridge. A successful bus check alone cannot guarantee a tree.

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

Use the login's `WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR` and compositor IPC
settings in the **runtime**. IPC credentials must agree with the display
peer. A previously recognized provider that stops answering can return
`window_enumeration_failed`. A successful partial inventory is marked
`inventory.completeness:"partial"`. Check `get_screen_size` separately
from capture. `frame_origin` maps its top-left corner into desktop layout
coordinates and `monitors` identifies powered outputs.

- **Sway** uses `SWAYSOCK` for IDs, focus and placement. Prefer exact
  toplevel pixels where available. An output crop requires an unobscured,
  single-output window and a matching pixel map. Shared pointer and
  keyboard input use advertised protocols.
- **niri** uses its own IPC and keymap. Check [placement and output limits](#niri).
- **Hyprland** uses `HYPRLAND_INSTANCE_SIGNATURE` for stock IPC. Window
  export, IPC discovery and the optional [v3 agent seats](#hyprland-input-v3)
  are separate capabilities.
- **GNOME** uses the [verified Shell helper](#gnomemutter) on supported
  versions. On Shell 50+ leave it disabled.
- **KDE/KWin** separates `cua-driver kwin-capture status` from the installed
  KWin effect and the input grant. The capture and activation switch is off
  by default. The operator's `kwin-capture on` or `off` takes effect on the
  next call. A saved screenshot denial keeps it off unless the operator
  explicitly configured a persistent override. Targeted raw foreground
  input also requires the matching protocol 2 input gate and usable libei.
  Without a gate expect `foreground_unavailable`. If the gate interrupts
  dispatch, inspect the result and actual state before any further input.
- **Umbriel** uses `UMBRIEL_SOCKET` for confirmed target IDs and focus.
  Verify capture and the input sender separately.
- **Generic Wayland** can expose `xdg-output` layout, foreign toplevels,
  exact ext capture or an accessibility-only inventory. Never infer a window
  crop from an app title. A portal display grant covers a broader scope.
- The optional **`cua-compositor`** runs a private desktop. Its attested
  `CUA_INJECT_SOCKET` can send per-surface input. When an explicitly requested
  `CUA_WAYLAND_NEST` fails to start, stop and report that failure.

**Desktop `type_text` gives the exact text or a refusal.** A refused text sends
no key at all and returns `code: "foreground_unavailable"`, `effect: "none"` and
a detail ending in `nothing was typed`, on libei, niri, wtype and Hyprland alike.
Enter such text with `set_value`, or `clipboard_write` and then `hotkey ctrl+v`.

- On libei, keys follow the active layout and the lock keys. KWin 6.8 and Mutter
  report them over libei. When nothing has been reported yet, the driver taps
  Shift once before its first text, because KWin 6.8 reports only changes. Earlier
  KWin is asked over D-Bus (`org.kde.keyboard`, through `gdbus`) and
  `org_kde_kwin_keystate` version 5, which reports the lock keys and whether a
  modifier key is held.
- KWin 6.3 to 6.5 offers `org_kde_kwin_keystate` only to a program whose desktop
  entry lists it in `X-KDE-Wayland-Interfaces`. Without that, or on KWin before
  6.3, whose version doesn't report modifier keys, typing keys is refused, since
  a held Shift would change digits as well as letters. A keymap with several
  layouts is refused when the active one can't be read.
- Also refused: a character the active layout has only behind Ctrl, Alt or Super
  or on a key apps drop, while a modifier key is held or latched, and any control
  character except a line feed, carriage return or tab. A carriage return and
  line feed pair is one press of Return.
- On KWin 6.8, a line with no line break goes through `ei_text`, which types
  characters the layout lacks, unless an X11 app has or may have focus: X11 apps
  lose those characters, so that text goes as keys or is refused. A compositor
  with `ei_text` and no keyboard types a line only when no X11 app may have
  focus, and refuses line breaks. If the driver
  can't tell, because the X server doesn't answer within 250 ms or `DISPLAY` is
  unset while an X socket exists, it treats an X11 app as focused.
- A long text waits as long as it keeps moving. Text with line breaks that needs
  `ei_text` takes about 100 ms per line. If EIS stops acknowledging for 5 s, the
  error says how far the text got, so read the field before retrying.

For video, check [RECORDING.md](RECORDING.md). WinRects supplies GNOME
desktop frames, wlr screencopy uses `wf-recorder` and portal ScreenCast
requires `portal-capture`, PipeWire, monitor consent and FFmpeg. The
standard Linux release enables `portal-input` only. Nix builds enable both
features. Source builds can select `portal-libei` for both. Check
`manifest.features` on the actual runtime before promising recording.

Standard Wayland has no general client protocol for raw input to an arbitrary
occluded surface. Background AX actions can still deliver through AT-SPI, and
a PX left click can deliver when hit-testing resolves to an actionable AT-SPI
control. Other focus-bound background pointer and keyboard shapes return an
exact `background_unavailable` result. They do not report success after a
silent drop.

Outside an explicitly enabled, qualified compositor-owned background route,
raw Wayland input requires explicitly authorized `delivery_mode:"foreground"`.
The driver activates the selected target through a verified compositor adapter
before dispatch. If the compositor has no target-addressable activation or input backend, the call
refuses before sending input. Reconstructing coordinates alone does not make
raw background PX possible on a standard compositor.

### GNOME/Mutter

- **Supported Shell versions.** The WinRects helper supports GNOME Shell 45
  to 49. On GNOME Shell 50 or newer, keep it disabled. If an older copy is
  still active, leave disabling it to the user or trusted host before any
  helper diagnostics.
- **Shell attestation.** The driver uses the WinRects helper only when its
  bus owner also owns `org.gnome.Shell` and runs a root-owned `gnome-shell`
  image that no other user can write.
- **Helper API and window capture.** Standard window screenshots use the
  helper's `CaptureWindow` on API 9 or later, which captures the window's own
  actor even when another window covers it. An older or unverified helper
  cannot substitute a crop of the Shell stage. Inspect `screenshot_error`
  and use the returned tree if available. API 10 adds scaled previews.
  The loaded helper version changes after a fresh login. On supported
  versions, inspect it with
  `gdbus call --session --dest org.cua.WinRects --object-path /org/cua/WinRects --method org.cua.WinRects.GetVersion`.
- **Window scope.** AT-SPI can expose multiple trees per process or omit a
  window the Shell has mapped. Element tokens, pixel hit-tests and element
  bounds are bound to one exact Shell window only when the driver proves
  which AT-SPI top-level belongs to it, by geometry correlation or because the
  helper lists that window as the process's only window. Otherwise
  `get_window_state` marks the tree `degraded`
  (`accessibility_window_identity_unproven`) and omits element tokens. Treat
  any returned element frames as unverified. Using a token invalidated by
  that read returns `stale_element_token`. A token that
  still resolves but whose window membership cannot be proved refuses with
  `window_scope_unproven` before any input, and a background pixel click
  returns `background_unavailable`. Read that exact window again after its
  other windows (often a menu or popover) close, or use an authorized
  foreground pixel click. Without the helper, an application with one AT-SPI
  top-level can still use the window handle from the AT-SPI window list for
  semantic reads and actions.
- **Shell prompts.** Polkit authentication and keyring prompts are drawn by
  the Shell, not by an application window, so the helper's window list does
  not include them. While one is open, its input grab blocks ordinary pointer
  and keyboard delivery to application windows; it does not prove that an
  AT-SPI action had no effect. When full-display capture is authorized, find
  the prompt with `get_desktop_state` (pass `screenshot_out_file` to write the
  PNG to disk). Leave the prompt to the user or trusted host under the
  [permission-prompt rule](SKILL.md#rules).

### Hyprland input v3

Use the [matched release kit](https://github.com/trycua/cua/blob/main/libs/cua-driver/hyprland-plugin/packaging/release/USAGE.md)
for the exact running Hyprland ABI and compiler toolchain. The driver installer
does not install the plugin. A discovery-only build cannot deliver input.
Production input uses protocol 3 over `cua-input-v3.sock` and optionally
`cua-input-v3-2.sock`. A socket on disk does not establish client admission.
After a compositor upgrade, match the plugin again and start a fresh desktop.

Driver admits each action through its normal shared permission, resource, and
lifecycle policy. There is no additional Omarchy approval panel or external
signer. The plugin accepts the trusted desktop account over same-user local
sockets; this does not sandbox native code running as that user. Application
qualification is a compatibility check, not authorization.

Background input reaches any native Wayland app that binds the agent seats
(GTK 3 and 4 and Qt 6 apps do). Before each action, Driver checks that the
compositor reports the target as a native Wayland window of that process;
XWayland windows refuse with `client_xwayland`. The plugin refuses an app that
never bound the agent seat with `client_not_bound`: Chromium and Electron bind
only the user's seat, so use the browser tools for their pages. Qt 6 apps take
background clicks, scrolls and drags, but refuse keys
(`client_drops_background_keys`): Qt sends keys only to the window the user has
active.

An app you have checked yourself can skip that quirk refusal. List its absolute
executable path, one per line (`#` starts a comment), in
`$XDG_CONFIG_HOME/cua-driver/hyprland-apps.txt` (`~/.config/cua-driver/` by
default). Driver matches each entry, symlinks resolved, against the target's
`/proc/<pid>/exe`. A dispatch admitted this way carries `admission: "user"` and
says the user qualified the app, not Cua. The list lifts only quirk refusals:
XWayland, `client_not_bound` (Chromium, Electron) and the plugin's own checks
still refuse.

The plugin separately binds the exact live native surface and checks geometry,
desktop availability, and primary-client and other-lane conflicts. Each
background lane publishes a private canonical `evdev`/`pc105`/`us` keymap, so
user options such as Caps Lock remapped to Ctrl or Super do not alter agent key
semantics. A physical keymap transition cancels existing authority; use a fresh
action afterward. Multiple agent layout groups, Unicode, IME input, arbitrary
held-key streams, and modified pointer gestures remain outside this scope.
Chromium, Electron, and XWayland raw background input are outside this scope.
AT-SPI routes retain their separate behavior.

Two compositor seats, `Cua-Agent` and `Cua-Agent-2`, persist across configuration
disable/re-enable. Each connection claims one lane, and each admitted action
requires a fresh target binding. Plugin replacement requires a desktop restart;
do not treat historical experiment reload workarounds as a supported lifecycle.
Refusals never authorize a hidden foreground fallback, display wake, or session
unlock. A dispatch acknowledgement is `effect:"unverifiable"`; verify the
application effect from fresh state. Do not replay canceled, partial, or unknown
actions.

The plugin also supports an explicitly requested foreground route, advertised
by the plugin as `foreground_target:true`. It binds the exact native top-level
surface on the compositor thread and intentionally changes primary focus and,
for pointer actions, cursor position. It does not restore the previous focus or
cursor. The canonical
native harness covers defined GTK3, Electron, and Tauri foreground cases. It refuses
held physical input, grabs, constraints, drag-and-drop, ambiguous primary seat
bindings, and non-neutral keyboard modifiers. Background refusal never selects
this route automatically. Driver expands bounded ASCII text under the exact
US keymap; Unicode and IME remain outside its raw-input scope. Foreground
pointer-only actions are layout-independent. Foreground keyboard actions leave
the user's Num Lock and Caps Lock untouched. They work with Num Lock on and with
keymap options that leave every typing and modifier key unchanged, such as
`compose:caps`. They refuse before any input under Caps Lock
(`foreground_keyboard_caps_lock`), for a keypad key that Num Lock changes
(`foreground_keyboard_numlock_keypad`), and for a different layout or remapped
key (`foreground_unsupported_layout`). Ask the user to turn Caps Lock off, or
use the equivalent non-keypad key, instead of retrying the same call.

### niri

Verify `NIRI_SOCKET` and `WAYLAND_DISPLAY` belong to the same process.
Without an explicit socket, the driver checks the matching display name
and peer PID in `XDG_RUNTIME_DIR`. niri 25.08+ supplies layout. The driver
uses niri's keymap and checks focus for raw keys. It does not fall back
to portal/libei input. Semantic actions can still work in the background.

- Use a reported position, including `tile_pos_in_workspace_view` for a
  tiled client. Some releases, including 26.04, omit tile placement.
  A window can have a size without a desktop origin. Inspect `geometry_status`.
- An advertised exact toplevel source can capture covered content. A crop
  needs an unambiguous placement on one output without overlap. A floating
  window over the target can block the crop and pointer targeting.
- Desktop capture and desktop input use the combined frame of the outputs.
  With multiple outputs an eligible window can still be captured on its own
  output. **Window-coordinate pointer input requires one enabled output.**
  Never convert a refused window action to desktop input without authorization.
- Reobserve after workspace scrolling, moves or layout changes. A moving
  window, focus mismatch or ambiguous target can refuse before dispatch.
  If the toolkit frame includes shadows the driver cannot explain, check
  `frame_suppressed_reason`. A host can configure niri's `prefer-no-csd`.
- Foreground gestures attempt to restore prior focus on niri. Right clicks
  and `set_value` can leave the target focused for a menu. Use
  `bring_to_front` only when persistent activation is authorized.

## Quick triage

If a tool call surprises you on Linux:

1. Run `cua-driver doctor --json` in the server environment. Check
   `session`, `build_features`, `helpers` and `operations` under `capabilities`.
   `--strict` makes warnings fail the exit status and JSON `ok` check.
   The `video_encoder` probe runs `ffmpeg -version`. Encoder availability
   alone cannot prove display access or monitor consent.
2. Compare with `check_permissions` on the live host. The check ignores
   `prompt` and never requests a portal grant. Review `limited`,
   `consent_required`, `untested` and `unavailable` separately. For
   XWayland-only inventory restart the runtime with native opt-in when needed.
3. For `degraded:true` read `degraded_reason`. Check the direct AT-SPI
   address or the desktop user's bus, the toolkit accessibility bridge,
   registration scope and the time budget. Some apps populate lazily.
   For `screenshot_error` follow [capture recovery](#capture-recovery).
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

| Session | Start with | Main limit |
| --- | --- | --- |
| X11 / XWayland | Exact XID, AT-SPI or target events | Toolkit restrictions and X11-only inventory |
| Sway | IPC placement and verified crop | Shared raw input follows focus |
| niri | Placed window or exact toplevel source | One output for window pointer input |
| Hyprland | Stock IPC and optional v3 seats | Native client must bind the selected seat |
| GNOME | WinRects 45–49 and the input grant | Keep the helper disabled on Shell 50+ |
| KWin | Capture setting, protocol 2 gate and libei | Separate authorization and helper checks |
| Umbriel / generic | Inspect available IPC, toplevels and senders | No portable forced activation or window resize |
| Nested `cua-compositor` | Attested private socket | Only the private desktop |

See [WORKFLOW.md](WORKFLOW.md) for exact targeting and verification and `RECORDING.md` for session
recording.

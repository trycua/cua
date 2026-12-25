# Desktop action support

This ledger records the canonical Rust harness contracts for Windows, macOS,
and Linux. It is derived from typed `CaseSpec` rows and accepted E2E evidence,
not from a successful driver response alone.

- **Delivered** means a fixture-owned state change was observed.
- **Refused** means the exact structured refusal code and all required desktop
  side-effect oracles passed.
- **Gap** means unsupported or not yet proven. A missing row is never evidence
  that an action is impossible.

AX and PX describe how the target is selected. They do not require the same
delivery backend: a PX target may be hit-tested and delivered through AX/UIA
when that is the background-safe route.

## Accepted baselines

| Environment | Exact source | Accepted evidence |
| --- | --- | --- |
| Windows/Win32 | `64e82449` | Run `29257963004`: 122/122 rows, 99 delivered and 23 exact refusals |
| macOS/Quartz | `0b9b5d94` and `64e82449` | Logged-in local matrix: 138 deliveries and 6 exact refusals passed; one cursor-interrupted row passed alone on the final head, for effective 145/145 coverage |
| Linux/X11 | `268a6ab1` | Run `29254936043`: 116/116 rows, 75 delivered and 41 exact refusals |
| Linux/Sway | `268a6ab1` and `64e82449` | Run `29255208927` passed native and capture 36/36; run `29257961614` passed shared 80/80, for effective 116/116 coverage |
| Linux/niri | `48ad4918fc43d9e3dcc0b0365d4973a35d48e3e9` | Run [`39243725489`](https://github.com/ayagmar/cua/actions/runs/39243725489) passed native 39/39, capture 8/8, and shared 85/85 on nested niri 26.04, for 132/132 rows: 84 delivered and 48 exact refusals. Sway run [`39243729097`](https://github.com/ayagmar/cua/actions/runs/39243729097) passed 132/132, 85 delivered and 47 exact refusals; macOS unit run [`39243741639`](https://github.com/ayagmar/cua/actions/runs/39243741639) passed. A local capture smoke at scale 1.5 passed 8/8 |

## Shared web harnesses

Foreground rows listed here are delivered for both AX and PX.

| OS | Harness | Background delivered | Background refused |
| --- | --- | --- | --- |
| Windows | Electron | left click and child window AX/PX | right click and double click AX/PX, plus drag PX: `background_occluded`; type text, press key, hotkey, and scroll AX/PX plus editor save AX: `background_unavailable`; `start_minimized` launch: `background_unavailable` when Windows denies the foreground lock, with no process spawned |
| Windows | Tauri | left/right/double click AX/PX, type text AX/PX, press key AX/PX, child window AX/PX, scroll AX, editor save AX | hotkey AX/PX and scroll PX: `background_unavailable`; drag PX: `background_occluded` |
| macOS | Electron | left/right/double click AX/PX, type text AX/PX, press key AX/PX, hotkey AX/PX, child window AX/PX, editor save AX, drag PX (sent from the app's main process; refuses with `background_unavailable` when the app's inspector is off) | scroll AX/PX: `background_unavailable` |
| macOS | Tauri | left/right/double click AX/PX, type text AX/PX, press key AX/PX, hotkey AX/PX, scroll AX/PX, child window AX/PX, editor save AX | drag PX: `background_unavailable` |
| macOS | WKWebView | left/right/double click AX/PX, type text AX/PX, press key AX/PX, hotkey AX/PX, scroll AX/PX, child window AX/PX, editor save AX | drag PX: `background_unavailable` |
| Linux X11 | Electron | Background AX left click and child-window actions deliver with strict focus, z-order, cursor, and input-leak oracles | Background PX left click, AX/PX right and double click, PX child window and drag, AX/PX keyboard and scroll, and AX editor save return exact `background_unavailable` |
| Linux X11 | Tauri | Background AX/PX left click and child-window actions deliver with strict focus, z-order, cursor, and input-leak oracles | Other background pointer, keyboard, scroll, drag, and editor-save shapes return exact `background_unavailable` |
| Linux Sway | Electron | The full 40-cell catalog has accepted fixture-owned evidence; safe semantic and compositor routes deliver | Focus-bound and raw background shapes without a target-addressed route return their declared exact refusal |
| Linux Sway | Tauri | The full 40-cell WebKitGTK catalog has accepted fixture-owned evidence, including roleless WebProcess targeting | Focus-bound and raw background shapes without a target-addressed route return their declared exact refusal |

All shared background rows require fixture state, focus, z-order, and
no-leaked-input evidence. Windows, macOS, and X11 also require cursor
preservation. Wayland reports the cursor oracle as unsupported until the
environment can prove it; [issue #2194](https://github.com/trycua/cua/issues/2194)
tracks possible observer routes.
Foreground rows require fixture state and retain a video plus before/after turn
evidence.

## Native Windows

| Harness | Proven contracts | Refusals and gaps |
| --- | --- | --- |
| WPF | Native AX controls; background combo selection, left click, and value changes; PX background left click through UIA hit-testing; foreground pointer gestures | Background F5 and PX drag are `background_unavailable`. Additional PX gesture rows remain unproven. |
| WinUI3 | Current UIA control, value, selection, popup, and slider rows | Background right/double-click refusal behavior and broader PX coverage remain unproven. |
| WebView2 | CDP page operations; native PX background left click through UIA hit-testing | Native keyboard and broader pointer cells remain unproven outside the shared Tauri/Electron hosts. |

`background_uipi_blocked` is a production refusal code with no canonical
elevated fixture today. It must not be counted as covered until a controlled
integrity-level harness can exercise it.

## Native macOS

| Harness | Proven contracts | Refusals and gaps |
| --- | --- | --- |
| AppKit | AX tree/capture; AX background left click, set value, and type text; PX background left/right/double click and slider drag; PX foreground right/double click and slider drag; AX foreground/background scroll; desktop PX foreground left click | A background drag that starts an AppKit drag-and-drop session (table reordering) returns `background_unavailable` with `reason: drag_and_drop_session`. Native press key, hotkey, AX-addressed right/double click, and broader control combinations remain unproven. |
| SwiftUI | AX tree/capture; AX background left click and set value; AX background menu-button press, with the menu items in the next snapshot; foreground popover-trigger activation | The fixture proves `popover_open=true`, but the transient panel remains absent from targeted AX enumeration. Other native pointer and keyboard combinations remain unproven. |
| WKWebView | Full 40-cell shared-web catalog through the dedicated repo-local native host | PX background drag is delivered to the window without moving the pointer (CUA-1207); not yet re-run on this host. The other 39 shared cells deliver. Native host-specific controls are outside this fixture. |

## Native Linux

Linux is recorded per display server and compositor because Wayland protocols
are capabilities, not one uniform API.

| Environment | Proven contracts | Refusals and gaps |
| --- | --- | --- |
| X11/Openbox | Exact run `29254936043` passed all 116 declared outcomes: 75 deliveries and 41 exact refusals. GTK3 AT-SPI actions and values, foreground XTest pointer/keyboard routes, capture, desktop scope, and the complete Electron/Tauri catalog all reached fixture-owned oracles. | Xvfb does not prove the real-Xorg MPX/uinput background pointer route. The GTK3 drag route below uses a separate XI2 device. Other toolkits that reject XSendEvent retain exact refusals. |
| Sway/wlroots | Runs `29255208927` and `29257961614` passed the complete 116 outcomes: native and capture 36/36, then shared 80/80. The Electron, Tauri, GTK3, capture, and desktop-scope catalogs used window identity and geometry from a Sway IPC adapter that has since been removed, and external fixture oracles. | Gap: the matrix has not run without that adapter. On Sway 1.9, window capture refuses with `surface_identity_unproven`, and pointer input aimed inside a tiled window with `window_position_unproven`. Stock Wayland cannot target raw focus-bound input at an occluded surface. Those rows retain exact refusals; another wlroots compositor is not assumed equivalent until a material divergence is reported and tested. Exact cursor preservation remains unproven and is tracked in [issue #2194](https://github.com/trycua/cua/issues/2194). |
| niri | Run [`39243725489`](https://github.com/ayagmar/cua/actions/runs/39243725489) at `48ad4918fc43d9e3dcc0b0365d4973a35d48e3e9` passed all 132 declared outcomes on nested niri 26.04, through a niri IPC adapter that has since been removed. | Gap: the matrix has not run on the standard protocols niri offers. The driver no longer reads window positions, focus or the keymap from niri. |
| GNOME/Mutter | AT-SPI handles semantic actions. Persistent portal/libei sessions deliver desktop-scope pointer and keyboard input. On a scaled output, `get_desktop_state` (including display metadata) and desktop input share Mutter's logical layout (from `zxdg_output_manager_v1`), so a pixel read off the screenshot is the point clicked. An earlier GTK3 pass, 31/31 on GNOME 46, used a Shell helper the driver no longer uses. | Gap: the matrix has not run without that helper. Window capture, `bring_to_front` and foreground input at a window refuse, because Mutter offers no protocol for them. Portal video and a shared Electron/Tauri GNOME run remain open. |
| KDE/KWin | AT-SPI, and desktop-scope pointer and keyboard input through portal/libei. | Gap: no behavioral matrix is accepted. Portal/libei delivery follows the focus and KWin offers no protocol that activates or captures one window, so window capture, `bring_to_front` and raw input at a window refuse. Before KWin 6.8, text with line breaks and text for an X11 app refuse. |
| Nested `cua-compositor` | The optional backend owns its nested session and is covered by typed shared, native, and capture catalogs. Run `29197643541` passed native GTK3 31/31; run `29197887387` passed capture/scope 5/5. Full shared run `29199596935` passed 26/36 Electron rows before the occluded-subtree and wheel-frame repairs. | The lane remains experimental. The accepted full shared run still has 10 failures; focused replacement runs reduce that set but do not promote the environment. Unicode text and a canonical parallel-drag row remain unproven. This private route is not evidence of a stock-Wayland capability. |

On Xvfb with Openbox or Xfwm4, an unmodified primary-button GTK3 drag can
use the XTEST slave of an XI2-only master pointer. The driver checks the
requested path before pressing. A foreign window covering a point returns
`target_occluded`. Choose exposed points on the same controls.

Openbox can raise a GTK3 modal and its parent without changing keyboard
focus. For background AT-SPI edits and actions, the driver can temporarily
keep the parent below the active client while the toolkit maps the prompt.
It skips this change if the parent already has a special layer or the move
would cross another normal window. The guard is bounded to the immediate
reaction interval. Later application timers can still raise a window.

Xfwm4 4.18 [forces focus on a newly mapped modal](https://github.com/xfce-mirror/xfwm4/blob/xfwm4-4.18.0/src/focus.c#L143-L209).
In an isolated X11 session a non-focusing GTK3 modal took keyboard focus
and rose above the user even with `_NET_WM_STATE_BELOW` on its parent.
An external driver cannot undo that initial focus change after the map.

PX background left-click rows may resolve the screen point to an actionable
AT-SPI node. Such a pass proves the public PX-addressed behavior and its desktop
side effects, but it does not prove raw pixel delivery to canvases or games.

## Maintenance rule

Update this document only when a typed row is added, removed, or changes
contract and an empirical run supports the change. Keep unsupported delivery
as an exact refusal where the driver can determine it before dispatch. When an
OS API reports success but offers no effect read-back, retain a visible gap
rather than inventing a fixture-specific refusal in production code.

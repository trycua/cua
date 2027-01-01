// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One registry for the desktop. Only platform features and their help text
//! vary. Delivery, session state and operator grants never select a schema.

use crate::{image_utils::MAX_JPEG_QUALITY, tool_schema as schema, wire::ToolDef};
use cua_driver_contract::Platform::{self, *};
use serde_json::{json, Value};
use Operation::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Click,
    Hover,
    PressKey,
    TypeText,
    Scroll,
    Drag,
    SetValue,
    Window,
    Desktop,
    ListWindows,
    Activate,
    ListApps,
    Launch,
    Kill,
    SetFrame,
    Menu,
    SetCursor,
    CursorState,
    Permissions,
    /// The tools of one OS.
    AgentDisplay,
    ParallelDrag,
    WindowReport,
}

impl Operation {
    pub fn name(self) -> &'static str {
        match self {
            Click => "click",
            Hover => "hover",
            PressKey => "press_key",
            TypeText => "type_text",
            Scroll => "scroll",
            Drag => "drag",
            SetValue => "set_value",
            Window => "get_window_state",
            Desktop => "get_desktop_state",
            ListWindows => "list_windows",
            Activate => "bring_to_front",
            ListApps => "list_apps",
            Launch => "launch_app",
            Kill => "kill_app",
            SetFrame => "set_window_frame",
            Menu => "invoke_menu",
            SetCursor => "set_agent_cursor",
            CursorState => "get_agent_cursor_state",
            Permissions => "check_permissions",
            AgentDisplay => "agent_display",
            ParallelDrag => "parallel_mouse_drag",
            WindowReport => "debug_window_info",
        }
    }

    pub fn definition(self, platform: Platform) -> ToolDef {
        if let Some(definition) = crate::wire::extra::definition(self) {
            return definition;
        }
        let name = self.name();
        if matches!(self, SetFrame | Menu | SetCursor | CursorState) {
            let contract = cua_driver_contract::tool_contract(name).expect("desktop contract");
            return ToolDef {
                name: contract.name,
                description: contract.description,
                input_schema: contract.input_schema,
                read_only: contract.annotations.read_only,
                destructive: contract.annotations.destructive,
                idempotent: contract.annotations.idempotent,
                open_world: contract.annotations.open_world,
            };
        }
        ToolDef {
            name: name.into(),
            description: if self == ListApps {
                format!(
                    "{}\n\nThe default_apps summary lists permitted OS handlers and preferred apps by category. \
                     Each entry includes name, identifier and source (os_default, running or installed).",
                    self.description(platform)
                )
            } else {
                self.description(platform).into()
            },
            input_schema: self.input_schema(platform),
            read_only: matches!(self, ListApps | ListWindows | Desktop | Window)
                || (self == Permissions && platform != Macos),
            destructive: matches!(self, Click | PressKey | TypeText | Drag | SetValue | Kill),
            idempotent: matches!(
                self,
                Hover | ListApps | ListWindows | Activate | Kill | Permissions
            ) || (platform != Linux && matches!(self, Launch | SetValue)),
            open_world: matches!(
                self,
                Click | PressKey | TypeText | Scroll | Drag | SetValue | Launch
            ),
        }
    }

    fn description(self, platform: Platform) -> &'static str {
        match self {
            Click => match platform {
                Linux => "Prefer `pid` and `element_token` from the latest window tree. For a missing or custom-drawn \
                    target, use window_id and window screenshot x/y. Out-of-window points are refused. Check \
                    window_point and screen_point in the result.\n\nBackground pixel clicks try the accessible \
                    action or container selection first, then the virtual pointer. A newly opened menu returns \
                    popup.window_id for get_window_state. X11 supports left, middle, right and modifiers. Native \
                    Wayland supports left, right and double clicks but no modifiers. Clicks there that need the \
                    pointer require delivery_mode \"foreground\".",
                Windows => "Use an element_token from this turn's latest get_window_state for UIA actions, including on \
                    minimized or hidden windows. Use action:\"expand\" for a dropdown. For custom surfaces use x/y \
                    in the visible window's screenshot. Choose exactly one addressing mode. Window scope requires \
                    pid. Desktop scope omits it.\n\nTry background first. Pixel clicks try UIA Invoke before \
                    PostMessage. If neither can deliver, background_unavailable signals that foreground input may be \
                    needed. Foreground clicks can take focus. debug_image_out is unsupported.",
                Macos => "Use element_token from the latest AX tree for this window. For custom surfaces use visible \
                    window screenshot x/y. Right-click on a token uses AXShowMenu. A double-click uses AXOpen where \
                    advertised, otherwise the element centre. Middle-click uses its centre. Use show_alternate_ui \
                    for supported hover controls. To hover, use the hover tool.\n\nA popup press waits up to 1 s for items and leaves the menu \
                    open. Prefer set_value for a known choice. Background presses that would raise a web select or \
                    covered popup are refused (select_menu_would_raise_window or background_unavailable with \
                    popup_menu_would_raise_window). A menu button can raise its window. It waits for 3 s of keyboard \
                    and button inactivity and 0.5 s of pointer inactivity. After 8 s, user_busy means nothing was \
                    sent.",
            },
            Hover => match platform {
                Macos => "Move the pointer to x,y without pressing a button. Use it for hover-only toolbars and \
                    tooltips.\n\nWith a window target, x,y are that window's get_window_state screenshot pixels, \
                    so get_desktop_state is not needed. delivery_mode \"background\" (default) hovers without \
                    moving the user's pointer where the app allows it (AXShowAlternateUI, Electron pages). \
                    delivery_mode \"foreground\" moves the real pointer to that window point and leaves it \
                    there, so hover-only controls and native tooltips appear. It does not raise the window and \
                    refuses a covered point. Then call get_window_state to read what appeared.\n\nWith a \
                    desktop target, x,y are get_desktop_state screenshot pixels and the real pointer moves. With \
                    no target, only the drawn agent cursor moves.",
                Linux => "Move the pointer to x,y without pressing a button. Use it for hover-only toolbars and \
                    tooltips.\n\nWith a window target, x,y are that window's get_window_state screenshot pixels, \
                    so get_desktop_state is not needed. The app is hovered through a separate pointer (X11, or \
                    Hyprland with the Cua plugin) and the user's pointer never moves. The result says whether \
                    the app saw the hover. On X11 the call holds the point for dwell_ms and returns any tooltip \
                    or popup that appeared.\n\nWith a desktop target, x,y are get_desktop_state screenshot \
                    pixels and the real pointer moves there and stays. Add dwell_ms on X11 to read a tooltip \
                    the separate pointer cannot show (GTK3). With no target, only the drawn agent cursor moves.",
                Windows => "Move the pointer to x,y without pressing a button. Use it for hover-only toolbars and \
                    tooltips.\n\nWith a desktop target, x,y are get_desktop_state screenshot pixels and the \
                    real pointer moves there and stays, so hover-only controls and native tooltips appear. Then \
                    call get_window_state to read them.\n\nWith a window target, x,y are that window's \
                    get_window_state screenshot pixels, but only the drawn agent cursor moves, in either \
                    delivery_mode, and the app sees no hover. The same holds with no target.",
            },
            PressKey => match platform {
                Linux => "Press and release a key in the target window. For a shortcut, pass modifiers \
                    (key \"c\", modifiers [\"ctrl\"]) or one string (\"ctrl+c\").",
                Windows => "Press and release one key. Specify window_id when the pid owns multiple windows. Background \
                    uses PostMessage or a matching UIA accelerator for XAML shortcuts. Use modifiers for \
                    chords.\n\nWith element_token, foreground focuses the control first. Background posts to the \
                    exact native HWND without establishing focus for later keys. WebView targets may use a focus \
                    click. Unsafe background delivery returns background_unavailable.",
                Macos => "Press and release one key (return, tab, escape, arrows, space, delete, home, end, pageup, \
                    pagedown, f1–f12, letter or digit). For a shortcut, pass modifiers (key \"c\", modifiers \
                    [\"cmd\"]) or one string (\"cmd+c\"). Background posts to the pid or uses menu shortcut handling. \
                    Foreground requires window_id and sends HID events.\n\nAn element_token focuses that element \
                    first. target_focus_unconfirmed means no key was sent. On covered popup buttons, background up, \
                    down, space or return can fail with background_unavailable (popup_menu_would_raise_window). Use \
                    set_value for the option. A native AX value or selection change confirms the key. Otherwise the \
                    effect is unverifiable.",
            },
            TypeText => match platform {
                Linux => "Type via AT-SPI or key events. Foreground input can change focus.",
                Windows => "Insert text at the focused control, or supply element_token to replace the UIA value. Use \
                    press_key with optional modifiers for special keys. Background WM_CHAR works on legacy Win32 \
                    controls. Use a token for XAML targets that drop it. Native ConsoleHost on Windows ARM64 refuses \
                    synthesized text.\n\nForeground input can replace the exact focused, writable, empty UIA \
                    Document when supported. This checks value and caret, but may lose formatting or undo history. \
                    Packaged Notepad instead gets the text at the caret or over the selection, with formatting and \
                    undo kept. A browser echo cannot prove renderer acceptance. After the write starts, inspect an \
                    unverifiable outcome before retrying. No automatic native replay.\n\ndelay_ms=0 batches up to 16 UTF-16 \
                    units. A positive delay paces keys for autocomplete. Remaining text after partial acceptance is \
                    paced. UIA writes are atomic.",
                Macos => "Insert at the token or focused element with AXSelectedText. For special keys and shortcuts use \
                    press_key. If AX is unsupported or unsafe, use key events within the transport budget. Longer \
                    inputs return a safe chunk size. target_focus_unconfirmed means no key was sent.\n\nAX echoes \
                    cannot confirm web input. Inspect the screenshot for an unverifiable result or use \
                    get_browser_state and browser_cdp with Input.insertText. Some web views refuse background \
                    delivery. For embedded web fields, x/y without a token clicks then types. Open closed controls \
                    with AX first. Use foreground only if background delivery fails.",
            },
            Scroll => match platform {
                Linux => "Scroll the target pid's focused region via XSendEvent Button4/5. direction required; by \
                    defaults to line, amount defaults to 3.",
                Windows => "Scroll the target pid's focused region.\n\nWindows transport: WM_VSCROLL / WM_HSCROLL posted to \
                    the window — the same events the OS sends when scrollbars or trackpads scroll, so any window \
                    that handles scrollbars correctly responds to this. Swift uses synthesized keystrokes (PageDown \
                    / arrow keys) via auth-signed SLEventPostToPid; both approaches reach backgrounded \
                    windows.\n\nMapping: `by: \"page\"` → SB_PAGEDOWN/UP/LEFT/RIGHT × amount; `by: \"line\"` → \
                    SB_LINEDOWN/UP/LEFT/RIGHT × amount.\n\n`element_token` resolves the snapshot \
                    element and its window, then scrolls that element through UIA ScrollPattern; when the \
                    element has no UIA scroll route, scroll falls back to the window-level path for its \
                    delivery_mode.",
                Macos => "Scroll the target pid.\n- Targeted wheel: pass `element_token` (preferred) or window-local `x, \
                    y`. Sends a real wheel event at that point, so it scrolls whatever is under it. The only way to \
                    scroll nested `overflow:auto` regions in web views.\n- Keystroke: no target, just pid + \
                    direction. PageDown/PageUp (by='page') or arrows (by='line') on the focused \
                    scroller.\n\nElectron windows, and Chromium browser windows that are not in front, drop \
                    background wheel events and keystrokes. A background scroll there sends nothing and \
                    returns `background_unavailable`: scroll the page with `browser_cdp`, or use \
                    `bring_to_front` or `delivery_mode:\"foreground\"` if the window may come \
                    forward.\n`amount` is wheel notches (targeted) or key repetitions (keystroke).",
            },
            Drag => match platform {
                Linux => "Drag between window screenshot points (straight from_x/from_y to to_x/to_y, or a continuous \
                    multi-point `path` of [[x, y], ...] waypoints). The X11 background virtual pointer (mpx_pointer) holds \
                    the button through the path. A covering app causes target_occluded. A dialog in this app can \
                    receive the drag. GTK3 on Xvfb with Openbox or Xfwm4 supports unmodified left drags. Unsupported \
                    background input returns background_unavailable.",
                Windows => "Drag between window screenshot points (straight from_x/from_y to to_x/to_y, or a continuous \
                    multi-point `path` of [[x, y], ...] waypoints). Background title-bar moves, border resizes and modified \
                    drags return background_unavailable. A background drag whose source starts OLE drag and drop gets \
                    Escape instead of a release and returns background_unavailable (drag_and_drop_session). Foreground activates the window and refuses with \
                    foreground_unavailable if the start is still covered. Foreground and desktop drags use SendInput \
                    to hold modifiers through release.",
                Macos => "Drag between window screenshot points (straight from_x/from_y to to_x/to_y, or a continuous \
                    multi-point `path` of [[x, y], ...] waypoints). Modifiers stay held. Increase duration_ms and steps for \
                    a slower, smoother drag.\n\nBackground window drags leave the physical pointer and frontmost \
                    window in place. Electron uses the app’s main process for pointer capture and HTML5 drops. An \
                    unresolved native drag session returns background_unavailable (drag_and_drop_session). For an \
                    already bound browser tab use browser_cdp with Input.dispatchMouseEvent. Check the image or AX \
                    tree before retrying. Retry in foreground only if nothing changed. This fronts the window and \
                    moves the physical pointer.",
            },
            SetValue => match platform {
                Linux => "Set value of an AT-SPI element via SetValue action.",
                Windows => "Set the token's UIA ValuePattern. Native Win32 edits use EM_SETSEL and EM_REPLACESEL to notify \
                    the app (EN_CHANGE) without taking focus. Multiline edits store CR LF. Use type_text for inputs \
                    requiring keystrokes.\n\nNative Win32 combos select matching text and send CBN_SELENDOK and \
                    CBN_SELCHANGE. Editable combos accept typed text. Missing list options are refused with \
                    available choices. For other combos a UIA write may leave selection unchanged.",
                Macos => "Replace a token's value. Native non-secure single-line fields receive a typed replacement and \
                    end editing. Other fields use AXValue, which web inputs may ignore. Check `committed` for \
                    committed, not_committed or unproven. A committed edit does not prove a disk save.\n\nChoose a \
                    popup option by title or value (case-insensitive). Unknown values list options. A native menu \
                    may briefly open. Covered background popups use closed type-select with readback and may \
                    activate the app internally while the user keeps keyboard focus. If unavailable, \
                    background_unavailable has the reason popup_menu_would_raise_window. A note names any focus \
                    or stacking change that was put back.\n\nFor a Calc cell the Name Box receives the \
                    address, then the cell receives one entry and Return. Empty clears it. Tabs and returns are \
                    refused. A note says when the cell reads something else. On the Name Box itself, the value navigates to a cell.\n\nFor a \
                    Finder file name cell pass the full name including extension. Renaming uses scripting and disk \
                    readback and may prompt for Automation consent. With --no-automation-prompts missing consent \
                    returns permission_denied. Get Info's Name field returns set_value_unavailable.",
            },
            Window => match platform {
                Linux => "Read a window's AT-SPI tree and screenshot. Compare both. For row [N] use element_token \
                    `<snapshot_id>:N`. Each tree read replaces this session's tokens for that window. Use \
                    `since:\"latest\"` for changes or `query` to narrow a large tree. Truncated results are \
                    partial.\n\n`@(cx,cy) WxH` and screenshot_frame use the delivered image's pixels for clicks and \
                    hovers. `frame` uses screen coordinates. frame_scale reports resizing (default cap 1568 px and \
                    1.15 MP). On Wayland, surface_identity_unproven omits the image when the surface cannot be \
                    identified. window_minimized omits stale KWin images. screen_locked omits stale images while the \
                    session screen is locked.\n\nFor an open context menu or popover, read the click result's \
                    `popup.window_id` to get its item tokens. These windows are absent from list_windows.",
                Windows => "Read the UIA tree and screenshot of one HWND. window_id must belong to pid. No other window is \
                    substituted. Read before element actions and use `<snapshot_id>:N` as the element_token for row \
                    [N]. A new tree replaces this session's tokens for that window. Use `since:\"latest\"` for \
                    changes or `query` to narrow a large tree. Truncated results are partial. UIA may supply \
                    automation_id and flag password fields with is_password.\n\nCross-check the image. Click in \
                    delivered screenshot pixels (centre of screenshot_frame). `frame` uses desktop coordinates and \
                    frame_scale reports resizing. Browser permission bubbles can lie outside the window. Check \
                    capture_coverage. For page dialogs use browser_cdp with Page.handleJavaScriptDialog. After an \
                    ineffective action, use a fresh get_desktop_state only if authorized for desktop input, then \
                    verify with another desktop snapshot.",
                Macos => "Read a window's AX tree and screenshot. Cross-check virtualized rows against the image. Prefer \
                    element_token `<snapshot_id>:N` for row [N]. A new tree replaces this session's tokens for that \
                    window. Use `since:\"latest\"` for changes or `query` to narrow a large tree. Truncated results \
                    are partial.\n\nFor window_not_found or window_pid_mismatch refresh both IDs via list_windows (Open/Save panels \
                    may have another owner). For ax_window_unresolved or ax_app_launching retry the read. A popup's ax_host_window_id \
                    identifies its tree. Closed menus expose only titles. Use invoke_menu for a known path.\n\nFor \
                    app_unresponsive wait and read again. For screen_locked wake and unlock the Mac first. \
                    Foreground input would reach the lock screen. capture_unavailable omits \
                    the image but leaves AX data valid.",
            },
            Desktop => match platform {
                Linux => "Capture the full display in the desktop action coordinate frame. Use the returned PNG directly \
                    for desktop actions with the same display_id. Omit it for the default desktop. \
                    No AT-SPI walk.\n\nFor only the screen size or the pointer position, with no screenshot, pass \
                    metadata_only \"display\" or \"pointer\".",
                Windows => "Capture the full display in true screen pixels, full size unless `max_image_dimension` caps it. \
                    Use its PNG for desktop actions with the same display_id. Omit it for the default desktop. \
                    Returns the true screen size. Vision-only: no UIA \
                    tree walk.\n\nFor only the screen size or the pointer position, with no screenshot, pass \
                    metadata_only \"display\" or \"pointer\".",
                Macos => "Capture the full display. The long edge is capped at `max_image_dimension` (the configured \
                    default, 1366 px, unless given; pass 0 for full-size native capture); pixels of the returned \
                    image map back to the screen through the session's desktop capture scale or its `capture_id`. \
                    Use its PNG for desktop actions with the same display_id. Omit it for the default desktop. \
                    Returns the true screen size and backing scale \
                    factor. Vision-only: no AX tree walk.\n\nFor only the screen size or the pointer position, with no screenshot, pass \
                    metadata_only \"display\" or \"pointer\".",
            },
            ListWindows => match platform {
                Linux => "List top-level windows. Each record includes z_index (integer or null; higher values are closer \
                    to the front; null means stacking order is unavailable and callers must not infer one). To \
                    select a frontmost candidate, take the maximum integer z_index; if every value is null, use an \
                    explicit fallback instead of relying on array order. Filter with `app` or `pid`: an unfiltered \
                    call lists every window on the host.",
                Windows => "List every top-level window currently known to the window manager. Each record self-contains \
                    its owning app identity so the caller never has to join back against list_apps.\n\nUse this — \
                    not list_apps — for any window-level reasoning: \"does this app have a visible window right \
                    now?\", \"which of this pid's windows is the main one?\".\n\nPer-record fields: window_id \
                    (HWND), pid + app_name, title, bounds {x, y, width, height}, layer (always 0), z_index (integer \
                    or null; higher values are closer to the front; null means stacking order is unavailable and \
                    callers must not infer one), is_on_screen, minimized. To select a frontmost candidate, take the \
                    maximum integer z_index; if every value is null, use an explicit fallback instead of relying on \
                    array order. The macOS-specific on_current_space / space_ids fields are omitted on Windows; \
                    current_space_id is null.\n\nInputs: pid (optional pid filter), app (app-name filter), \
                    on_screen_only (bool, default false). Filter with app or pid: an unfiltered call lists every \
                    window. The driver's own overlay is omitted.",
                Macos => "List top-level windows known to WindowServer, including off-screen ones (minimized, other \
                    Space, hidden): without `pid`, normal windows (layer 0) and modal panels (visible, panel-sized \
                    layer-8 windows: alerts, open and save panels, app-modal dialogs); with `pid`, every layer. Use \
                    it to find a `pid` and `window_id` for get_window_state; filter with `app` or `pid`, because an \
                    unfiltered call lists every window on the host. AppKit-internal helper windows and the driver's \
                    own overlay are omitted. Skip entries with kind \"window_sharing_indicator\" (macOS capture \
                    indicator) or \"passive_popup\" (a nonmodal popup such as autocomplete while another window \
                    keeps keyboard focus) when choosing an input window.\n\nPer record: window_id, pid, app_name, \
                    title, bounds, layer, z_index, is_on_screen, space_ids, current_space_id, on_current_space, and \
                    kind on a sharing indicator or passive popup. For the frontmost window take the maximum integer \
                    z_index; null means stacking is unavailable, so do not infer it from array order.",
            },
            Activate => match platform {
                Linux => "Persistently activate a window. Activation does not bind subsequent input to that window: \
                    focus may change before an independent input call. This deliberately breaks the \
                    no-foreground contract and is not part of the normal input ladder. For an ordinary \
                    `background_unavailable` response, retry only the refused action with \
                    `delivery_mode:\"foreground\"`; the input tool performs its own activate, act, and restore \
                    sequence. Use `bring_to_front` only for a focus-proxy surface that must remain foreground across \
                    multiple calls, such as a remote desktop session, or when repeated action-scoped activation \
                    prevents the remote surface from accepting input. X11: EWMH _NET_ACTIVE_WINDOW activation (the \
                    `wmctrl -a` equivalent, with proper timestamp handling to beat focus-stealing prevention). \
                    Wayland: activates through a target-addressable compositor adapter (wlroots foreign-toplevel or \
                    the GNOME Shell helper) and refuses when the compositor offers no safe adapter. Matches the \
                    macOS / Windows bring_to_front rung.",
                Windows => "Activate `pid`'s window (or `window_id` if specified) -- bring it to the OS foreground. \
                    \n\n**This deliberately breaks the no-foreground contract.** It is not part of the normal input \
                    ladder. For an ordinary `background_unavailable` response, retry only the refused action with \
                    `delivery_mode:\"foreground\"`; the input tool performs its own activate, act, and restore \
                    sequence. Use `bring_to_front` only for a focus-proxy surface that must remain foreground across \
                    multiple calls, such as an RDP or Windows App session, or when repeated action-scoped activation \
                    prevents the remote surface from accepting input. \n\nImplementation uses the \
                    `AttachThreadInput` trick to bypass Windows' foreground-lock when the daemon is not at UIAccess \
                    integrity. Returns `previous_window_id` and `front_window_id` so callers can later restore. \
                    Windows only; macOS / Linux return an error pointing at platform-native alternatives.",
                Macos => "Persistently activate an app and leave it in the foreground. Most input does not need this; use \
                    it only for a focus-proxy surface that must remain foreground across interactions. With \
                    window_id, success means the exact ordinary macOS window was independently verified as the \
                    frontmost process's focused window and the front window of that process on the display it sits \
                    on. Another app's window can still lie over part of it. Request \
                    acceptance alone is never reported as activation. This DOES steal foreground and does NOT restore the previously frontmost \
                    application.",
            },
            ListApps => match platform {
                Linux => "List Linux apps — both currently running and installed-but-not-running — with per-app state \
                    flags:\n\n- running: is a process for this app live? (pid is 0 when false)\n- active: reserved \
                    (Linux X11/Wayland focus model differs from frontmost-app); always false.\n- kind: `\"desktop\"` \
                    for XDG `.desktop` launcher entries.\n- launch_path: the launcher command from `Exec=` (field \
                    codes stripped). Pass to `launch_app(launch_path=...)`.\n- bundle_id: the XDG \"desktop file \
                    id\" — the `.desktop` file's path relative to its XDG `applications/` root with the `.desktop` \
                    suffix stripped and path separators replaced with `-` (e.g. `kde4/konqbrowser.desktop` → \
                    `kde4-konqbrowser`).\n- last_used: RFC3339 mtime of the `.desktop` file, when readable.\n- \
                    windows: the app's current top-level windows (same records as list_windows); empty for a process \
                    without one.\n\nRunning apps come from `/proc`. Installed apps come from XDG Desktop Entry files \
                    in $XDG_DATA_HOME/applications and each $XDG_DATA_DIRS entry's applications/ subdir. Entries \
                    with `NoDisplay=true` or `Hidden=true` are filtered. A `.desktop` file whose launcher matches a \
                    running process (by basename), or whose WM_CLASS a top-level window carries, is merged into a \
                    single entry with `running: true`.\n\nUse this for \"is X installed?\" as well as \"is X \
                    running?\". For per-window state — visibility, geometry, titles — call list_windows instead.",
                Windows => "List Windows apps — both currently running and installed-but-not-running — with per-app state \
                    flags:\n\n- running: is a process for this app live? (pid is 0 when false)\n- active: is it the \
                    system-frontmost app? (implies running)\n- kind: `\"desktop\"` for `.exe`-backed apps (resolved \
                    from Start-Menu shortcuts) or `\"uwp\"` for packaged store apps.\n- launch_path: what \
                    `launch_app` would consume.\n* desktop: full `.exe` commandline (path + any arguments preserved \
                    from the source `.lnk`; the exe is quoted when it contains whitespace).\n* uwp: \
                    `shell:appsFolder\\{PackageFamilyName}!{AppId}` where `{AppId}` falls back to `App` when the \
                    package manifest does not expose a specific Application.Id.\n- last_used: RFC3339 mtime of the \
                    launcher (`.lnk` for desktop, package install location for UWP), when readable.\n\nRunning apps \
                    are derived from visible top-level windows + the foreground pid (mirrors \
                    NSApplicationActivationPolicyRegular's intent: background services and console processes are \
                    excluded). Installed apps are merged from Start-Menu `.lnk` enumeration and the WinRT \
                    PackageManager — running processes whose executable matches a Start-Menu target, and running \
                    packaged apps whose package identity matches a `uwp` entry, are folded into a single entry with \
                    `running: true`.\n\nUse this for \"is X installed?\" as well as \"is X running?\". For \
                    per-window state — on-screen, minimized, window titles — call list_windows instead. For just \
                    opening an app — running or not — call launch_app({path: ...}) directly; list_apps is not a \
                    prerequisite.",
                Macos => "List macOS apps — both currently running and installed-but-not-running — with per-app state \
                    flags:\n\n- running: is a process for this app live? (pid is 0 when false)\n- active: is it the \
                    system-frontmost app? (implies running)\n- launch_path: filesystem path to the `.app` bundle, \
                    when known. Pass this as `name` to `launch_app` to start the app cold.\n- kind: `\"desktop\"` \
                    for `.app` bundles on macOS.\n- last_used: RFC3339 timestamp from the bundle's filesystem mtime, \
                    when readable.\n\nFields that are unknown (bundle_id, launch_path, kind, last_used) are null.\n\nStandalone running entries include only apps with \
                    NSApplicationActivationPolicyRegular — background helpers and system UI agents are filtered out. \
                    Installed apps resolve their running/pid state against all live processes by bundle identifier, \
                    so an installed app whose process runs as an accessory (LSUIElement / menu-bar apps, e.g. Cua \
                    Driver itself) still reports its live pid. Installed apps come from scanning /Applications, \
                    /Applications/Utilities, ~/Applications, /System/Applications, and \
                    /System/Applications/Utilities.\n\nUse this for \"is X installed?\" as well as \"is X \
                    running?\"; the list includes every installed app. To get an open app's pid and window_id, call \
                    list_windows({app: \"Name\"}) instead, which also gives per-window state (on-screen, \
                    on-current-Space, minimized, window titles). For just opening an app — running or not — call \
                    launch_app({bundle_id: ...}) directly; list_apps is not a prerequisite.",
            },
            Launch => match platform {
                Linux => "Launch a Linux app in the background. Provide launch_path (preferred — round-trip the value \
                    from list_apps), name (tried as a direct command, then matched against installed .desktop \
                    applications, then handed to xdg-open if it is a URL or existing file path), or urls (list of \
                    URLs to open). For HTTP(S) URLs alone the driver resolves the OS default browser, checks \
                    exclusions, and opens its desktop entry. Resolution precedence: urls > launch_path > name. \
                    bundle_id is accepted but \
                    ignored on Linux, so it cannot launch an app by itself. Errors when the name resolves to \
                    nothing launchable.",
                Windows => "Launch a Windows app hidden — the driver never brings the target to the foreground, the \
                    target's window is launched with SW_SHOWNOACTIVATE so it does not steal focus from whatever is \
                    currently frontmost.\n\nProvide either `bundle_id` / `name` / `aumid` (resolved as below) or \
                    `path` (full path to an executable). If both `name` and `path` are given, `path` wins. `urls` \
                    opens each URL in the default browser without activating it. For HTTP(S) URLs alone the driver \
                    checks the OS association against exclusions before dispatch.\n\nRouting order: explicit `aumid` \
                    (or a `bundle_id` containing `!`) activates the packaged app via \
                    `IApplicationActivationManager::ActivateApplication`, which captures the real packaged-process \
                    pid — required on Win11 for built-in apps like Notepad, Calculator, and Paint, which now ship as \
                    Microsoft Store packages where the legacy .exe in System32 is a ~7 KB stub that exits \
                    immediately. A plain `name` first attempts a `shell:AppsFolder` lookup; packaged matches use the \
                    activation manager while desktop registrations are launched through their shell parsing path. A \
                    miss falls back to ShellExecuteEx's PATH search.\n\nReturns the launched app's pid, name, active \
                    flag, AND a `windows` array — same per-window shape `list_windows` returns. When the launch \
                    settles but no window has materialized yet (transient; rare), `windows` comes back empty — call \
                    `list_windows(pid)` explicitly a moment later. `bundle_id` in the response is set to the AUMID \
                    actually used for packaged-app launches and `null` for ShellExecuteEx launches. When \
                    `ApplicationFrameHost.exe` owns a packaged app's frame, `pid` is that shared host (pass it with \
                    the window_id) and `app_pid` is the launched app's own process.\n\nWindows-only field: `path` \
                    (Swift uses `bundle_id` since macOS apps resolve via LaunchServices; Windows has no \
                    LaunchServices, so `path` is the canonical form). The macOS-specific `webkit_inspector_port`, \
                    `creates_new_application_instance`, and `additional_arguments` fields are accepted; \
                    `additional_arguments` is honored (forwarded as ShellExecuteEx parameters or as the AUMID \
                    activation arguments string). Packaged-app launches reuse an already-running instance by default \
                    when no `additional_arguments` or `urls` are supplied and honor \
                    `creates_new_application_instance: true` to force a new activation (while desktop ShellExecuteEx \
                    launches always create a new process). `webkit_inspector_port` currently no-ops on Windows.",
                Macos => "Launch a macOS app in the background — the target does NOT come to the foreground.\n\nProvide \
                    either `bundle_id` (preferred — unambiguous, e.g. `com.apple.calculator`) or `name` (e.g. \
                    \"Calculator\", or the absolute `.app` path from `list_apps` `launch_path`). If both are given, \
                    bundle_id wins. Omit both for HTTP(S) `urls` alone to use the OS default browser. An excluded \
                    default is refused.\n\nOptional `urls` are handed to the app as open targets — for Finder, pass a \
                    folder path to open a backgrounded Finder window there.\n\nBrowser DevTools setup belongs to \
                    `browser_prepare`, which can prove that a separate isolated profile is driver-owned before \
                    enabling CDP.\n\nOptional `webkit_inspector_port`: opens a WebKit inspector server on the \
                    specified port (sets WEBKIT_INSPECTOR_SERVER=127.0.0.1:N + TAURI_WEBVIEW_AUTOMATION=1). Use this \
                    for Tauri/WebKit-based apps.\n\nOptional `creates_new_application_instance`: when true, forces a \
                    new app instance even if one is already running (passes -n to open). Reach for this when another \
                    agent or session may drive the SAME app concurrently — it returns a fresh pid + window so each \
                    session acts on its own isolated window instead of clobbering one shared instance. Without it, \
                    single-instance apps (Calculator, many utilities) hand every caller the same window, so two \
                    sessions fight over it.\n\nOptional `additional_arguments`: extra argv strings appended after \
                    --args.\n\nReturns the launched app's pid, bundle_id, name, and a `windows` array (same shape as \
                    `list_windows`) so callers can skip an extra round-trip before `get_window_state(pid, \
                    window_id)`. `launch_state` distinguishes whether the request was sent, the process is running, \
                    and a window is ready. A note says so when the app came to the front by itself and stayed there.",
            },
            Kill => match platform {
                Linux => "Force-terminate a process by pid (kill -9 equivalent on Linux). Use as escalation when the \
                    cooperative close path failed to make the process exit. Unsaved state is lost — prefer the \
                    cooperative path first.",
                Windows => "Force-terminate a process by pid. Use when the standard close path (Alt+F4 / WM_CLOSE via \
                    `click` on the X button) fails to make the process exit — typical for UWP / WinUI3 apps \
                    (Calculator, Photos, modern Notepad) that route WM_CLOSE into a suspended-but-resident state. \
                    Equivalent to `taskkill /F /PID <pid>`. Unsaved state is lost. Prefer the click-the-X path \
                    first; only escalate to `kill_app` when polite close didn't terminate.",
                Macos => "Force-terminate a process by pid (kill -9 equivalent on macOS / Linux; taskkill /F equivalent \
                    on Windows). Use as escalation when the cooperative close path (press_key cmd+q on macOS, \
                    click-the-X on Windows) failed to make the process exit. Unsaved state is lost — prefer the \
                    cooperative path first.",
            },
            Permissions => match platform {
                Linux => "Check required permissions for cua-driver-rs on Linux.",
                Windows => "Report the answering process's Windows integrity level, UIA/PostMessage \
            availability, and `source` attribution (standalone `driver-daemon` vs direct or \
            embedded `host`, with `pid`, `parent_pid`, `session_id`, and `executable`). Bare \
            `cua-driver mcp` in an interactive session owns a direct runtime that inherits its \
            launcher's token, while `cua-driver call` and `cua-driver mcp --socket` execute in \
            the `cua-driver serve` daemon.",
                Macos => "Report TCC permission status and Secure Event Input state. Read-only by default. \
            Only a trusted setup route can request Accessibility and Screen Recording.\n\n\
            Returns: `accessibility`, `accessibility_scope` (`all_apps`, `per_app`, or `none`; \
            distinguishes macOS 27.3+ per-app \"Choose Apps\" access from all-applications trust), \
            `screen_recording` and optional `input_monitoring` \
            (TCC preflights; Input Monitoring is not used for sending input and is never requested), \
            `secure_event_input_enabled` (session-wide; null if unknown; true means macOS hides \
            key presses from event listeners, and the driver still sends keys), \
            `screen_recording_capturable` (a live ScreenCaptureKit \
            probe when `prompt` is true; null on read-only calls), \
            `direct_capture_status` (`ready`, `unavailable`, `timed_out`, `probe_failed`, \
            `blocked_by_screen_recording`, or `not_checked`), `direct_capture_error` (a structured \
            timeout/probe failure when applicable), `direct_capture_verification` (validated \
            source, UTC time, and bundle identity from an explicit grant probe), and `source` \
            (which TCC identity the \
            booleans reflect: the CuaDriver daemon vs the launching terminal/IDE). \
            macOS attributes grants to the responsible process, so a standalone call \
            from a terminal reports the terminal's grants, not the driver's. The \
            prompt-capable ScreenCaptureKit probe never runs when `prompt` is false. \
            Pass `probe_direct_capture:false` with `prompt:true` to register/request only \
            the two required TCC grants before separately explaining Tahoe's direct-capture \
            consent.",
            },
            _ => unreachable!("defined elsewhere"),
        }
    }

    fn input_schema(self, platform: Platform) -> Value {
        let mut properties = match self {
            Click => json!({
                "session": schema::session_schema(),
                "pid": {"type": "integer", "description": (match platform {
                    Linux => "Target process ID. Required unless scope is \"desktop\" or element_token is \
                        supplied (the token carries the pid).",
                    Windows => "Target process ID for window scope. Optional with element_token (the token \
                        carries the pid). Omit with scope=desktop for screen-absolute coordinates from \
                        get_desktop_state.",
                    Macos => "Target process ID. Optional with element_token (it carries the pid).",
                })},
                "window_id": {"type": "integer", "description": (match platform {
                    Linux => "Window id from list_windows. Required with x/y or element_index; optional with \
                        element_token (the token carries it).",
                    Windows => "HWND of the target window. Omit when element_token is supplied (the token carries it).",
                    Macos => "Target window ID. Omit with element_token.",
                })},
                "x": {"type": "number", "description": (match platform {
                    Linux => "Window-local pixel X of the target window's own get_window_state screenshot \
                        (0..screenshot_width). For get_desktop_state pixels pass scope:\"desktop\" (or \
                        coordinate_frame:\"desktop\").",
                    Windows => "X in window-local screenshot pixels — same space as the PNG get_window_state \
                        returns. Must be provided together with y.",
                    Macos => "X in screenshot pixels (get_window_state PNG, or get_desktop_state PNG for a desktop target).",
                })},
                "y": {"type": "number", "description": (match platform {
                    Linux => "Window-local pixel Y of the target window's own get_window_state screenshot \
                        (0..screenshot_height); see x.",
                    Windows => "Y in window-local screenshot pixels. Must be provided together with x.",
                    Macos => "Y in screenshot pixels from the image selected by target.",
                })},
                "element_token": schema::element_token_schema(),
                "capture_id": (match platform {
                    Linux => json!({"type": "string", "description": "Optional one-shot binding to the exact \
                        PNG returned by get_window_state or get_desktop_state. When present, x/y are \
                        interpreted in that capture and admitted before native dispatch."}),
                    Windows => json!({"type": "string", "minLength": 1,
                        "description": "Optional ID from get_window_state or get_desktop_state. When present, x \
                        and y are admitted against that exact capture and the ID is consumed before native \
                        dispatch."}),
                    Macos => json!({"type": "string", "description": "Optional capture ID from get_window_state \
                        or get_desktop_state. With x,y it is consumed atomically; stale or mismatched captures \
                        are refused."}),
                }),
                "button": schema::button_schema(),
                "hold": {"type":"string","enum":["down","up"],"description":"Press or release one unmodified button on a background window across calls. Match the window and button on release. Session cleanup releases remaining holds."},
                "count": (match platform {
                    Linux => json!({"type": "integer", "minimum": 1, "maximum": 3,
                        "description": "Number of clicks in one press train: 1 (default), 2 = double-click, 3 = \
                        triple-click (line/paragraph selection). There is no separate triple_click tool — pass \
                        count: 3 here."}),
                    Windows => json!({"type": "integer", "minimum": 1, "maximum": 3,
                        "description": "Click count — 1 (single), 2 (double), 3 (triple). Default 1."}),
                    Macos => json!({"type": "integer", "description": "Left clicks (1–3). Default 1."}),
                }),
                "modifier": (match platform {
                    Linux | Windows => schema::modifier_schema(),
                    Macos => json!({"type": "array", "items": {"type": "string"}, "description": "Modifier keys: cmd, shift, option/alt, ctrl."}),
                }),
                "scope": (match platform {
                    Linux | Windows => json!({"type": "string", "enum": ["window","desktop"], "default": "window",
                        "description": "Coordinate frame (default \"window\"). Pass \"desktop\" with x,y and no \
                        pid/window_id for a screen-absolute click in get_desktop_state coordinates."}),
                    Macos => json!({"type": "string", "enum": ["window","desktop"],
                        "description": "Default \"window\". \"desktop\": x,y with no pid/window_id are \
                        get_desktop_state screenshot pixels."}),
                }),
                "delivery_mode": (match platform {
                    Linux | Windows => delivery_mode(platform),
                    Macos => json!({"type": "string", "enum": ["background","foreground"],
                        "description": "Default \"background\" (no fronting). \"foreground\" briefly fronts the \
                        window, acts, then restores the prior app; needs window_id and is required for modified \
                        clicks. Escalate in order: AX element_token, background \
                        pixel, foreground, checking state between rungs; a click has no read-back except \
                        list-row selection."}),
                }),
            }),
            Hover => json!({
                "session": schema::session_schema(),
                "pid": {"type": "integer", "description": "Target process ID, with window_id. Same as a window target."},
                "window_id": {"type": "integer", "description": "Target window ID, with pid."},
                "x": {"type": "number", "description": "X in the target window's own get_window_state screenshot \
                    pixels, or in get_desktop_state pixels for a desktop target."},
                "y": {"type": "number", "description": "Y in the same screenshot as x."},
                "scope": {"type": "string", "enum": ["window","desktop"],
                    "description": "Default \"window\". \"desktop\", without pid/window_id, is the same as a \
                    desktop target."},
                "delivery_mode": schema::delivery_mode_schema_with(match platform {
                    Macos => "Window target: \"background\" (default) never moves the user's pointer. \
                        \"foreground\" moves the real pointer to that window point and leaves it there, so \
                        hover-only controls and native tooltips appear. Use it only when nobody is using this \
                        screen or the user agreed. A desktop target always moves the real pointer and refuses \
                        \"background\".",
                    Linux => "Window target: \"background\" (default) hovers through a separate pointer. \
                        \"foreground\" does not move the real pointer either. For that, use a desktop target, \
                        which refuses \"background\".",
                    Windows => "Window target: only the drawn agent cursor moves, in either mode. To move the \
                        real pointer use a desktop target, which refuses \"background\".",
                }),
            }),
            PressKey => json!({
                "session": schema::session_schema(),
                "pid": {"type": "integer", "description": (match platform {
                    Linux => "Target process ID. Omit with scope \"desktop\" to send the key to the focused application.",
                    Windows | Macos => "Target process ID.",
                })},
                "window_id": {"type": "integer", "description": (match platform {
                    Linux => "Window id from list_windows. Required with x/y or element_index; optional with \
                        element_token (the token carries it).",
                    Windows => "HWND for the target window. Omit when element_token is supplied; otherwise \
                        auto-resolves the pid's first visible window.",
                    Macos => "Target window; required for foreground. Does not raise by itself.",
                })},
                "key": {"type": "string", "description": (match platform {
                    Linux => "Key name: enter/return, tab, escape, space, backspace, delete, insert, home, end, \
                        pageup, pagedown, up, down, left, right, f1-f12, or any single ASCII character.",
                    Windows => "Key name (return/enter, tab, escape, backspace, up, down, left, right, space, \
                        delete, insert, home, end, pageup, pagedown, capslock, numlock, f1-f12, letter, digit).",
                    Macos => "Key name.",
                })},
                "modifiers": (match platform {
                    Linux => json!({"type": "array", "items": {"type": "string"},
                        "description": "Modifier keys held while the key is pressed: ctrl, shift, alt, super."}),
                    Windows => json!({"type": "array", "items": {"type": "string"},
                        "description": "Optional modifier names held while the key is pressed \
                        (ctrl/shift/alt/win)."}),
                    Macos => json!({"type": "array", "items": {"type": "string"}, "description": "cmd, shift, option/alt, ctrl, fn."}),
                }),
                "element_token": schema::element_token_schema(),
                "x": {"type": "number", "description": (match platform {
                    Linux => "Pixel X — the element px action form: pixel-click there to focus, then send the \
                        key. Use when the key must go to a Chromium/Electron surface the AX path can't focus. \
                        Pass with y, no element_token. Window-local pixels by default (same convention as \
                        click); for get_desktop_state pixels pass scope:\"desktop\" (or \
                        coordinate_frame:\"desktop\").",
                    Windows => "Window-local screenshot-pixel X — the element px action form: pixel-click there \
                        to focus, then send the key. Use when the key must go to a Chromium/Electron surface \
                        the UIA path can't focus. Pass with y, no element_token.",
                    Macos => "Screenshot-pixel X: pixel-click to focus, then send the key. With y, no element_token.",
                })},
                "y": {"type": "number", "description": (match platform {
                    Linux => "Pixel Y (see x).",
                    Windows => "Window-local screenshot-pixel Y (see x).",
                    Macos => "Screenshot-pixel Y (see x).",
                })},
                "scope": (match platform {
                    Linux => json!({"type": "string", "enum": ["window","desktop"], "default": "window",
                        "description": "Use \"desktop\" with no pid to send the key to the focused application. \
                        Default \"window\"."}),
                    Windows => json!({"type": "string", "enum": ["window","desktop"],
                        "description": "Use desktop with no pid/window_id to send the key to the current \
                        foreground application."}),
                    Macos => json!({"type": "string", "enum": ["window","desktop"], "default": "window",
                        "description": "\"desktop\" with no pid/window_id sends to the frontmost app."}),
                }),
                "delivery_mode": (match platform {
                    Linux | Windows => delivery_mode(platform),
                    Macos => schema::delivery_mode_schema_with("Default \"background\": no fronting or focus \
                        steal. \"foreground\": briefly front the window, act, restore the prior app; last \
                        resort when background did not land."),
                }),
            }),
            TypeText => json!({
                "session": schema::session_schema(),
                "pid": {"type": "integer", "description": (match platform {
                    Linux => "Target process ID. Omit with scope \"desktop\" to type into the focused application.",
                    Windows | Macos => "Target process ID.",
                })},
                "window_id": {"type": "integer", "description": (match platform {
                    Linux => "Window id from list_windows. Required with x/y; optional with element_token (the \
                        token carries it).",
                    Windows => "HWND of the target window. Omit when element_token is supplied (the token carries it).",
                    Macos => "Window ID. Omit with element_token.",
                })},
                "text": {"type": "string", "description": (match platform {
                    Linux => "Text to type.",
                    Windows => "Text to insert at the focused element's cursor.",
                    Macos => "Text to insert.",
                })},
                "delay_ms": (match platform {
                    Linux => json!({"type": "integer", "minimum": 0, "maximum": 200,
                        "description": "Milliseconds between characters. Default 0 sends batched key events (up \
                        to 16 per batch; Return and Tab stay real key presses). A positive value sends one key \
                        per character with this pause, for debounced search boxes and autocomplete."}),
                    Windows => json!({"type": "integer", "minimum": 0, "maximum": 200,
                        "description": "Milliseconds between characters. Default 0 sends batched key events; a \
                        positive value sends one key per character with this pause."}),
                    Macos => json!({"type": "integer", "minimum": 0, "maximum": 200,
                        "description": "Ms between characters in the CGEvent fallback. Default 0: characters go \
                        in batched key events, fast. Set a positive value for one paced key per character \
                        (debounced search boxes)."}),
                }),
                "literal": {"type": "boolean", "description": "Type text exactly as given; by default a \
                    trailing run of unbalanced agent-protocol closing tags is dropped."},
                "element_token": (match platform {
                    Linux | Macos => schema::element_token_schema(),
                    Windows => json!({"type": "string", "pattern": "^s[0-9a-f]{8}:[0-9]+$",
                        "description": "Target the exact UIA field from get_window_state. Insert at the \
                        TextPattern selection or caret. If neither can be read in a nonempty field, append and \
                        report unverifiable. Only a synchronous full-value match confirms the write. A stale or \
                        missing readback after SetValue is unverifiable. Read again before retrying."}),
                }),
                "x": {"type": "number", "description": (match platform {
                    Linux => "With y and no token, click before typing to focus a rendered field. Use window \
                        screenshot pixels. For get_desktop_state pixels set scope:\"desktop\" or \
                        coordinate_frame:\"desktop\" to avoid clicking the wrong field.",
                    Windows => "Window-local screenshot-pixel X of the field to type into — the element px \
                        action form. Pass x,y (no element_token) and the tool pixel-clicks there to establish \
                        real renderer focus, then types. Use for Chromium/Electron inputs the UIA/WM_CHAR path \
                        can't reach. Read straight off the get_window_state PNG, same convention as click.",
                    Macos => "Screenshot-pixel X of the field (get_window_state PNG, as in click). With y and \
                        no element_token, pixel-clicks to focus, then types.",
                })},
                "y": {"type": "number", "description": (match platform {
                    Linux => "Pixel Y of the field (see x).",
                    Windows => "Window-local screenshot-pixel Y of the field (see x).",
                    Macos => "Screenshot-pixel Y (see x).",
                })},
                "scope": (match platform {
                    Linux => json!({"type": "string", "enum": ["window","desktop"], "default": "window",
                        "description": "Use \"desktop\" with no pid to type into the focused application. \
                        Default \"window\"."}),
                    Windows => json!({"type": "string", "enum": ["window","desktop"],
                        "description": "Use desktop with no pid/window_id to type into the current foreground \
                        application."}),
                    Macos => json!({"type": "string", "enum": ["window","desktop"], "default": "window",
                        "description": "\"desktop\" with no pid/window_id types into the frontmost app."}),
                }),
                "delivery_mode": (match platform {
                    Linux | Windows => delivery_mode(platform),
                    Macos => json!({"type": "string", "enum": ["background","foreground"],
                        "description": "Default \"background\": AX insert, then CGEvent keys, no focus steal. \
                        \"foreground\": front the window, type, restore; last resort for surfaces \
                        (WhatsApp/Catalyst) where background keys do not land."}),
                }),
            }),
            Scroll => json!({
                "session": schema::session_schema(),
                "pid": {"type": "integer", "description": (match platform {
                    Linux => "Target process ID. Required unless scope is \"desktop\" or element_token is \
                        supplied (the token carries the pid).",
                    Windows => "Target process ID for window scope. Optional with element_token (the token \
                        carries the pid). Omit with scope=desktop for screen-absolute coordinates from \
                        get_desktop_state.",
                    Macos => "Target process ID. Required unless scope is \"desktop\" or element_token is supplied.",
                })},
                "direction": {"type": "string", "enum": ["up","down","left","right"], "description": "Scroll direction."},
                "by": {"type": "string", "enum": ["line","page"], "description": "Scroll granularity. Default: line."},
                "amount": (match platform {
                    Linux => json!({"type": "integer", "minimum": 1, "maximum": 50, "description": "Number of scroll steps. Default: 3."}),
                    Windows => json!({"type": "integer", "minimum": 1, "maximum": 50, "description": "Number of scroll ticks. Default 3."}),
                    Macos => json!({"type": "integer", "minimum": 1, "maximum": 50,
                        "description": "Wheel notches or key repetitions, clamped to the maximum. Default 3."}),
                }),
                "window_id": {"type": "integer", "description": (match platform {
                    Linux => "Window id from list_windows. Required with x/y; optional with element_token (the \
                        token carries it).",
                    Windows => "HWND of the target window. Omit when element_token is supplied; otherwise \
                        auto-resolves the pid's first visible window.",
                    Macos => "Window ID. Required with x/y; optional with element_token.",
                })},
                "element_token": schema::element_token_schema(),
                "x": {"type": "number", "description": (match platform {
                    Linux => "Window-local screenshot-pixel X of the scroll target. Pass with y and without element_token.",
                    Windows => "With pid/window_id: window-local screenshot X used to target a nested scroll \
                        surface in foreground mode. Without pid/window_id: screen-absolute X for desktop scope. \
                        Must be paired with y.",
                    Macos => "Window-local screenshot X (get_window_state PNG). With y, wheel-scrolls at that \
                        point; needs window_id.",
                })},
                "y": {"type": "number", "description": (match platform {
                    Linux => "Window-local screenshot-pixel Y of the scroll target. Pass with x and without element_token.",
                    Windows => "With pid/window_id: window-local screenshot Y used to target a nested scroll \
                        surface in foreground mode. Without pid/window_id: screen-absolute Y for desktop scope. \
                        Must be paired with x.",
                    Macos => "Window-local screenshot Y.",
                })},
                "scope": (match platform {
                    Linux => json!({"type": "string", "enum": ["window","desktop"], "default": "window",
                        "description": "Use \"desktop\" with x,y and no pid/window_id for get_desktop_state \
                        screen coordinates; it always uses the real pointer, so it refuses an explicit \
                        delivery_mode \"background\" (omit delivery_mode or pass \"foreground\"). Default \
                        \"window\"."}),
                    Windows => json!({"type": "string", "enum": ["window","desktop"], "default": "window",
                        "description": "Use \"desktop\" with x,y and no pid/window_id for screen-absolute \
                        coordinates from get_desktop_state; it always uses the real pointer, so it refuses an \
                        explicit delivery_mode \"background\" (omit delivery_mode or pass \"foreground\"). \
                        Default \"window\"."}),
                    Macos => json!({"type": "string", "enum": ["window","desktop"], "default": "window",
                        "description": "\"desktop\" with x,y and no pid/window_id uses get_desktop_state \
                        coordinates; it always uses the real pointer, so it refuses an explicit delivery_mode \
                        \"background\" (omit delivery_mode or pass \"foreground\")."}),
                }),
                "delivery_mode": (match platform {
                    Linux | Windows => delivery_mode(platform),
                    Macos => schema::delivery_mode_schema_with("Default \"background\": no fronting or focus \
                        steal. \"foreground\": briefly front the window, act, restore the prior app; last \
                        resort when background did not land."),
                }),
            }),
            Drag => json!({
                "session": schema::session_schema(),
                "pid": {"type": "integer", "description": (match platform {
                    Linux => "Target process ID. Required unless scope is \"desktop\".",
                    Windows | Macos => "Target process ID.",
                })},
                "window_id": {"type": "integer", "description": (match platform {
                    Linux => "Target window XID. Required.",
                    Windows => "Target window handle (HWND). Optional — driver picks frontmost window of pid when omitted.",
                    Macos => "CGWindowID for the window the pixel coordinates were measured against. Optional \
                        only when pid owns exactly one eligible top-level window; otherwise the action refuses \
                        with ambiguous_window_target.",
                })},
                "from_x": {"type": "number", "description": (match platform {
                    Linux => "Drag start X: window-local pixels of the target window's own get_window_state \
                        screenshot; pass scope:\"desktop\" for get_desktop_state pixels.",
                    Windows => "Drag-start X in window-local screenshot pixels.",
                    Macos => "Drag-start X in window-local screenshot pixels. Top-left origin.",
                })},
                "from_y": {"type": "number", "description": (match platform {
                    Linux => "Drag start Y (same frame as from_x).",
                    Windows => "Drag-start Y in window-local screenshot pixels.",
                    Macos => "Drag-start Y in window-local screenshot pixels. Top-left origin.",
                })},
                "to_x": {"type": "number", "description": (match platform {
                    Linux => "Drag end X (same frame as from_x).",
                    Windows | Macos => "Drag-end X in window-local screenshot pixels.",
                })},
                "to_y": {"type": "number", "description": (match platform {
                    Linux => "Drag end Y (same frame as from_x).",
                    Windows | Macos => "Drag-end Y in window-local screenshot pixels.",
                })},
                "path": {
                    "type": "array",
                    "minItems": 2,
                    "maxItems": crate::os::MAX_DRAG_WAYPOINTS,
                    "items": {
                        "type": "array",
                        "minItems": 2,
                        "maxItems": 2,
                        "items": {"type": "number"}
                    },
                    "description": "Ordered waypoints [[x, y], ...] (2–400 points, same coordinate frame as \
                        from_x/from_y). Presses once at the first point, drags continuously through every waypoint, \
                        and releases once at the last. Alternative to from_x/from_y/to_x/to_y."
                },
                "duration_ms": (match platform {
                    Linux => json!({"type": "integer", "minimum": 0, "maximum": 10000, "description": "Total drag duration. Default: 500."}),
                    Windows => json!({"type": "integer", "minimum": 0, "maximum": 10000, "description": "Wall-clock duration of drag path. Default: 500."}),
                    Macos => json!({"type": "integer", "minimum": 0, "maximum": 10000,
                        "description": "Wall-clock duration of the drag path between mouseDown and mouseUp. \
                        Default: 500."}),
                }),
                "steps": (match platform {
                    Linux => json!({"type": "integer", "minimum": 1, "maximum": 200, "description": "Intermediate MotionNotify events. Default: 20."}),
                    Windows => json!({"type": "integer", "minimum": 1, "maximum": 200,
                        "description": "Number of intermediate WM_MOUSEMOVE events. Default: 20."}),
                    Macos => json!({"type": "integer", "minimum": 1, "maximum": 200,
                        "description": "Number of intermediate mouseDragged events linearly interpolated along \
                        the path. Default: 20."}),
                }),
                "modifier": (match platform {
                    Linux | Windows => schema::modifier_schema(),
                    Macos => json!({"type": "array", "items": {"type": "string"},
                        "description": "Modifier keys held across the entire gesture: cmd/shift/option/ctrl."}),
                }),
                "button": (match platform {
                    Linux | Windows => schema::button_schema(),
                    Macos => json!({"type": "string", "enum": ["left","right","middle"], "description": "Mouse button used for the drag. Default: left."}),
                }),
                "scope": (match platform {
                    Linux => json!({"type": "string", "enum": ["window","desktop"], "default": "window",
                        "description": "Use \"desktop\" with no pid/window_id for get_desktop_state screen \
                        coordinates. Default \"window\"."}),
                    Windows => json!({"type": "string", "enum": ["window","desktop"],
                        "description": "Use desktop with no pid/window_id for screen-absolute coordinates."}),
                    Macos => json!({"type": "string", "enum": ["window","desktop"], "default": "window",
                        "description": "Use desktop with no pid/window_id for get_desktop_state screenshot \
                        coordinates."}),
                }),
                "delivery_mode": (match platform {
                    Linux | Windows => delivery_mode(platform),
                    Macos => schema::delivery_mode_schema_with(DRAG_DELIVERY),
                }),
            }),
            SetValue => json!({
                "session": schema::session_schema(),
                "pid": {"type": "integer", "description": "Target process ID. Optional with element_token (the \
                    token carries the pid)."},
                "window_id": {"type": "integer", "description": (match platform {
                    Linux => "Omit when element_token is supplied (the token carries it).",
                    Windows => "HWND of the window. Omit when element_token is supplied (the token carries it).",
                    Macos => "Window ID. Omit with element_token.",
                })},
                "element_token": schema::element_token_schema(),
                "value": {"type": "string", "description": (match platform {
                    Linux => "New value. Written through AT-SPI EditableText/Value when the element exposes \
                        them; otherwise (GTK2 spin scales, VCL spin buttons, and Qt line edits and spin \
                        boxes, whose accessibility write would skip their validator) the field is clicked with \
                        the session's real pointer, its text selected and replaced through the virtual keyboard \
                        and committed with Tab, then read back.",
                    Windows => "New value. UIA will coerce to the element's native type.",
                    Macos => "New value, coerced to the element's type.",
                })},
            }),
            Window => json!({
                "session": schema::session_schema(),
                "pid": {"type": "integer", "description": (match platform {
                    Linux => "Process ID that owns the window.",
                    Windows => "Process ID from `list_apps`.",
                    Macos => "Target process ID.",
                })},
                "window_id": {"type": "integer", "description": (match platform {
                    Linux => "ID from list_windows or popup.window_id from a click. Defaults to the open popup, \
                        then the focused, active or largest window of pid.",
                    Windows => "HWND of the target window. Must belong to `pid`. Enumerate via `list_windows` \
                        or read from `launch_app`'s `windows` array.",
                    Macos => "Target window ID from list_windows.",
                })},
                "include_accessibility_tree": {"type": "boolean",
                    "description": "Default true. False returns only the screenshot and window metadata, \
                    preserving existing tokens. At least one of tree or screenshot is required."},
                "include_screenshot": {"type": "boolean", "description": (match platform {
                    Linux | Windows => "Default true. False returns the tree only.",
                    Macos => "Default true. False returns the tree only. screenshot_out_file still forces capture.",
                })},
                "screenshot_out_file": {"type": "string", "description": (match platform {
                    Linux => "When set, write the screenshot (PNG, or JPEG with screenshot_format:\"jpeg\") to \
                        this file path (~ expanded) instead of embedding base64 in the response. The structured output carries screenshot_file_path instead.",
                    Windows => "When set, write the screenshot (PNG, or JPEG with screenshot_format:\"jpeg\") to \
                        this file path instead of embedding base64 in the response. The structured output will contain `screenshot_file_path` instead.",
                    Macos => "When set, write the screenshot (PNG, or JPEG with screenshot_format:\"jpeg\") to \
                        this file path (~ expanded) instead of embedding base64 in the response. The structured \
                        output will contain screenshot_file_path instead.",
                })},
                "query": {"type": "string", "description": "Case-insensitive substring (a|b for either). \
                    Returns matching rows and ancestors with original indices. Compare returned_element_count \
                    and total_element_count."},
                "max_elements": (match platform {
                    Linux | Windows => json!({"type": "integer", "minimum": 1,
                        "description": "Walk limit (default 250 or saved setting, 5000 with full_output). With \
                        query, limits matching rows instead (default 5000). timeout_ms bounds the search."}),
                    Macos => json!({"type": "integer", "minimum": 1,
                        "description": "Walk limit (default 250 or saved setting, 2000 with full_output). With \
                        query, limits matching rows instead (default 2000). timeout_ms bounds the search."}),
                }),
                "max_depth": (match platform {
                    Linux => json!({"type": "integer", "minimum": 1,
                        "description": "AT-SPI depth excluding anonymous wrappers. Uncapped unless a default is \
                        saved for reads without query or full_output."}),
                    Windows => json!({"type": "integer", "minimum": 1,
                        "description": "UIA depth excluding anonymous Group/Pane/Custom wrappers. Raw depth \
                        capped at 25. Saved default applies without query or full_output."}),
                    Macos => json!({"type": "integer", "minimum": 1,
                        "description": "Cap on walk depth. Default 25, or the saved get_window_state.max_depth \
                        (25 with query or full_output:true)."}),
                }),
                "timeout_ms": schema::timeout_ms_schema(),
                "max_image_dimension": {"type": "integer", "minimum": 0,
                    "description": "Override the screenshot long-edge limit in pixels. 0 gives native resolution."},
                "screenshot_format": screenshot_format_schema(),
                "screenshot_quality": screenshot_quality_schema(),
            }),
            Desktop => json!({
                "display_id": super::selector_schema(self.name(), "display_id").expect("desktop selector"),
                "session": schema::session_schema(),
                "screenshot_out_file": {"type": "string", "description": "Write the screenshot (PNG, or \
                    JPEG with screenshot_format:\"jpeg\") here instead of base64."},
                "metadata_only": schema::desktop_metadata_schema(),
                "max_image_dimension": schema::desktop_max_image_dimension_schema(),
                "screenshot_format": screenshot_format_schema(),
                "screenshot_quality": screenshot_quality_schema(),
                "display_only": {"type": "boolean", "description": "Default false. Returns pixels for display \
                    without registering an action capture or changing the frame of desktop-scope x/y. The image \
                    cannot ground input actions."},
            }),
            ListWindows => json!({
                "pid": {"type": "integer", "description": (match platform {
                    Linux => "Only list windows owned by this process ID.",
                    Windows => "Optional pid filter. When set, only this pid's windows are returned.",
                    Macos => "Only this pid's windows, on every layer.",
                })},
                "app": {"type": "string", "description":crate::tool_args::LIST_WINDOWS_APP_FILTER_DESCRIPTION},
                "on_screen_only": {"type": "boolean", "description": (match platform {
                    Linux => "When true, filter to visible windows only. Default false.",
                    Windows => "When true, drop windows that aren't currently on-screen. Default false.",
                    Macos => "Drop windows not on the current Space.",
                })},
            }),
            Activate => json!({
                "pid": {"type": "integer", "description": (match platform {
                    Linux | Macos => "Process ID of the app to activate.",
                    Windows => "Target process ID.",
                })},
                "window_id": {"type": "integer", "description": (match platform {
                    Linux => "X11 window id (xid) to activate. If omitted, the first window of `pid` is used.",
                    Windows => "Optional HWND. Defaults to pid's first visible top-level window.",
                    Macos => "CGWindowID to verify as the focused, frontmost window. Omit to activate the app only.",
                })},
            }),
            ListApps => {
                use cua_driver_contract::ToolInput;
                cua_driver_contract::AppDiscoveryInput::input_schema()["properties"].take()
            }
            Launch => json!({
                "name": {"type": "string", "description": (match platform {
                    Linux => "App name or command to launch. Tried as a direct command first, then matched \
                        against installed .desktop applications (exact display name, desktop-file id, or Exec \
                        basename; else an unambiguous display-name substring).",
                    Windows => "App display name. Tried against the `shell:AppsFolder` index first for \
                        packaged-app lookup; on a miss, passed to ShellExecuteEx's PATH search.",
                    Macos => "App display name, or absolute path to a .app bundle (e.g. launch_path from \
                        list_apps). Used only when bundle_id is absent.",
                })},
                "bundle_id": {"type": "string", "description": (match platform {
                    Linux => "Accepted but ignored on Linux (macOS/Windows concept); pass launch_path, \
                        name or urls to launch.",
                    Windows => "App User Model ID (AUMID) for a packaged app — pattern \
                        `{PackageFamilyName}!{ApplicationId}`, e.g. \
                        `Microsoft.WindowsNotepad_8wekyb3d8bbwe!App`. Falls back to a `name` alias if no `!` is \
                        present. Either bundle_id, name, aumid, path, or launch_path must be provided.",
                    Macos => "App bundle identifier, e.g. com.apple.calculator. Preferred over name.",
                })},
                "urls": (match platform {
                    Linux => json!({"type": "array", "items": {"type": "string"}, "description": "HTTP(S) URLs alone open in the OS default browser. Other targets use xdg-open."}),
                    Windows => json!({"type": "array", "items": {"type": "string"},
                        "description": "URLs to open in the default browser via ShellExecuteEx (no activation)."}),
                    Macos => json!({"type": "array", "items": {"type": "string"},
                        "description": "HTTP(S) URLs alone open in the OS default browser. With an app, pass URLs \
                        or file paths (e.g. a folder for Finder)."}),
                }),
                "additional_arguments": (match platform {
                    Linux => json!({"type": "array", "items": {"type": "string"},
                        "description": "Extra command-line arguments passed to the launched process."}),
                    Windows => json!({"type": "array", "items": {"type": "string"},
                        "description": "Pass one argument per element without adding quotes. Windows quoting \
                        preserves spaces and literal quotes. Packaged apps receive the resulting command line \
                        as their activation string."}),
                    Macos => json!({"type": "array", "items": {"type": "string"}, "description": "Extra arguments appended after --args when launching."}),
                }),
            }),
            Kill => json!({
                "pid": {"type": "integer", "description": "PID of the process to terminate."},
            }),
            Permissions => match platform {
                Macos => json!({
                    "prompt": {
                        "type": "boolean",
                        "description": "Raise the system permission prompts for missing grants. Default false; only a trusted host setup route may set true.",
                        "default": false,
                    },
                    "probe_direct_capture": {
                        "type": "boolean",
                        "description": "When prompting and Screen Recording is granted, also run the live ScreenCaptureKit probe that may raise Tahoe's direct-capture consent. Default true. Set false for a staged Accessibility/Screen Recording request.",
                    },
                }),
                _ => json!({"prompt": {"type": "boolean", "description": format!(
                    "Accepted and ignored: {} has no permission prompts, so the call only reports state.",
                    if platform == Linux { "Linux" } else { "Windows" }
                )}}),
            },
            _ => unreachable!("defined elsewhere"),
        };
        match platform {
            Linux => {
                if matches!(self, Click | Hover | Scroll | Drag) {
                    properties["cursor_id"] = json!({"type": "string", "description": "Optional multi-cursor instance id. Default: 'default'."});
                }
                if matches!(self, Hover) {
                    properties["dwell_ms"] = json!({"type": "integer", "minimum": 50, "maximum": 5000,
                        "description": "X11: how long to hold the point while waiting for a tooltip or hover \
                        effect, in milliseconds. Returns early once a tooltip appears. A window target \
                        defaults to 900. A desktop target waits and reports only when this is set."});
                }
                if matches!(self, Click | PressKey | TypeText | Scroll | Drag) {
                    properties["coordinate_frame"] = coordinate_frame_schema();
                }
                if matches!(self, SetValue) {
                    properties["delivery_mode"] = delivery_mode(platform);
                }
                if matches!(self, Launch) {
                    properties["launch_path"] = json!({"type": "string",
                        "description": "Round-trip the `launch_path` returned by `list_apps` — the Exec= \
                        command from the .desktop file with XDG field codes already stripped. Takes \
                        precedence over name (urls, when given, win); split on whitespace and spawned \
                        directly, without a shell."});
                }
            }
            Windows => {
                if matches!(self, Click) {
                    properties["action"] = json!({"type": "string",
                        "description": "Accessibility action for an element_token target. \"select\" invokes UIA \
                        SelectionItemPattern for a single left click without modifiers, \"expand\" or \
                        \"collapse\" invokes UIA ExpandCollapsePattern. For MSAA split buttons, \"expand\" \
                        clicks the dropdown half. Omit for the default invoke."});
                }
                if matches!(self, SetValue) {
                    properties["delivery_mode"] = delivery_mode(platform);
                }
                if matches!(self, Launch) {
                    properties["launch_path"] = json!({"type": "string",
                        "description": "Round-trip the `launch_path` returned by `list_apps`. Highest \
                        precedence — when set, this exact string is handed to ShellExecuteEx unchanged. For \
                        Windows desktop apps it's the full `.exe` commandline (path + arguments preserved from \
                        the source shortcut); for UWP apps it's \
                        `shell:appsFolder\\{PackageFamilyName}!{AppId}`. For precise UWP pid capture, prefer \
                        `aumid` over `launch_path`."});
                    properties["aumid"] = json!({"type": "string",
                        "description": "Explicit AUMID for a packaged app. Cleaner alternative to overloading \
                        `bundle_id`. Takes precedence over `bundle_id` / `name` when present."});
                    properties["path"] = json!({"type": "string",
                        "description": "Full path to executable. Windows-only; takes precedence over \
                        name/bundle_id/aumid (but not over `launch_path`)."});
                    properties["webkit_inspector_port"] = json!({"type": "integer", "minimum": 0, "maximum": 65535, "description": "Accepted for cross-platform parity; no-op on Windows."});
                    properties["creates_new_application_instance"] = json!({"type": "boolean",
                        "description": "When true, force a new activation instead of reusing an already-running \
                        packaged-app instance (packaged apps reuse a running instance by default when no \
                        additional_arguments or urls are given; ShellExecuteEx desktop launches always create a \
                        new process)."});
                    properties["start_minimized"] = json!({"type": "boolean",
                        "description": "When true, launch the app's window minimized to the taskbar instead of \
                        restored-but-not-activated. Use this when the agent wants to drive the app entirely in \
                        the background — the user's previously-frontmost window (e.g. terminal) stays visually \
                        on top. Desktop launches hold the foreground lock through startup and use \
                        SW_SHOWMINNOACTIVE; packaged-app activation remains broker-controlled and receives a \
                        best-effort SW_SHOWMINNOACTIVE post-pass. UIA / background dispatch still work on a \
                        minimized window; only window screenshots and `delivery_mode:\"foreground\"` need it \
                        restored."});
                }
            }
            Macos => {
                if matches!(self, Click) {
                    properties["action"] = json!({"type": "string",
                        "description": "AX action: press (default), show_menu, pick, confirm, cancel, open, \
                        show_alternate_ui, show_default_ui; or an element's published custom_actions name or \
                        raw envelope. show_alternate_ui reveals hover-only controls on an element that lists \
                        it, without the pointer."});
                    properties["debug_image_out"] = json!({"type": "string",
                        "description": "Write a screenshot with a crosshair at (x, y) to this path. Needs \
                        window_id."});
                }
                if matches!(self, PressKey | TypeText) {
                    properties["locked_input"] = locked_input_schema();
                }
                if matches!(self, Window) {
                    properties["capture_timeout_ms"] = schema::capture_timeout_ms_schema();
                }
                if matches!(self, Launch) {
                    properties["webkit_inspector_port"] = json!({"type": "integer",
                        "minimum": 0, "maximum": 65535,
                        "description": "Open a WebKit inspector server on this port (sets \
                        WEBKIT_INSPECTOR_SERVER env var)."});
                    properties["creates_new_application_instance"] = json!({"type": "boolean",
                        "description": "When true, force a new app instance even if already running (open -n). \
                        Use for concurrent multi-agent/multi-session work so each session gets an isolated \
                        instance + window instead of sharing one — on single-instance apps (e.g. Calculator) \
                        every caller otherwise gets the same window and the sessions clobber each other."});
                }
            }
        }
        let mut schema = json!({"type": "object", "additionalProperties": false});
        schema["properties"] = properties;
        let required: &[&str] = match self {
            Click if platform != Windows => &[],
            Hover => &["x", "y"],
            PressKey => &["key"],
            TypeText => &["text"],
            Scroll => &["direction"],
            Drag => &[],
            SetValue => &["value"],
            Window if platform != Linux => &["pid", "window_id"],
            Window | Activate | Kill => &["pid"],
            _ => return schema,
        };
        schema["required"] = json!(required);
        if self == Window {
            crate::window_state_view::extend_input_schema(schema)
        } else {
            schema
        }
    }
}

fn screenshot_format_schema() -> Value {
    json!({"type": "string", "enum": ["png","jpeg"],
        "description": "Encoding of the returned screenshot. Default \"png\". \"jpeg\" is \
        smaller, drops alpha, and mints no capture_id (capture_id-bound tools need a PNG read); \
        pixel coordinates are unchanged."})
}

fn screenshot_quality_schema() -> Value {
    json!({"type": "integer", "minimum": 1, "maximum": MAX_JPEG_QUALITY,
        "description": "JPEG quality, 1-95, with screenshot_format:\"jpeg\" only. Default 85."})
}

fn delivery_mode(platform: Platform) -> Value {
    match platform {
        Linux => {
            let mut v = schema::delivery_mode_schema_with(
                "Background (default) avoids raising the window. X11 uses XTEST or a separate \
         XInput2 pointer. Wayland portal input goes to compositor focus and cannot target \
         an unfocused window. Missing libei returns background_unavailable. Explicit \
         foreground activates the target, sends input and attempts to restore prior focus.",
            );
            v["default"] = serde_json::json!("background");
            v
        }
        Windows => schema::delivery_mode_schema_with(
            "Always try background first (default). UIA Invoke or PostMessage keeps the user's \
         window in front. Only retry with foreground after background_unavailable or a \
         verified no-op. Never infer this from the app type. Foreground activates the target \
         for SendInput, then attempts to restore prior focus.",
        ),
        Macos => unreachable!("per-action description"),
    }
}

fn coordinate_frame_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["window", "desktop"],
        "description": "Use get_window_state pixels (default) or \"desktop\" for get_desktop_state \
            pixels translated to the target window. scope:\"desktop\" with pid/window_id also translates."
    })
}

fn locked_input_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "boolean",
        "description": "Send the keys even while the screen is locked, when window_id is its app's only \
            on-screen window and neither an element nor x,y is addressed. The lock hides the window from \
            accessibility, so the keys go unverified. Default false: a locked screen refuses."
    })
}

const DRAG_DELIVERY: &str = "Window-scoped drag on macOS: \"background\" (default) \
     posts the press, drag and release to the exact window (window_id required) without moving \
     the pointer, raising the window or taking the user's focus. \"foreground\" briefly fronts \
     the window, drives the physical pointer through the gesture, then restores the prior \
     frontmost app; use it only when a background drag had no effect. Desktop scope ignores \
     this field.";

#[test]
fn every_platform_advertises_the_same_screenshot_encoding_options() {
    for operation in [Desktop, Window] {
        for platform in [Linux, Windows, Macos] {
            let schema = operation.definition(platform).input_schema;
            let properties = &schema["properties"];
            assert_eq!(properties["screenshot_format"], screenshot_format_schema());
            assert_eq!(
                properties["screenshot_quality"],
                screenshot_quality_schema()
            );
            // T3 Code feature-detects the preview mode from this property.
            assert_eq!(properties["display_only"]["type"], "boolean");
            assert_eq!(schema["additionalProperties"], false);
            assert!(properties["screenshot_out_file"]["description"]
                .as_str()
                .unwrap()
                .contains("JPEG with screenshot_format"));
        }
    }
}

#[test]
fn window_reads_advertise_their_tree_and_image_controls() {
    for platform in [Linux, Windows, Macos] {
        let schema = Window.definition(platform).input_schema;
        let required = schema["required"].as_array().unwrap();
        assert!(required.contains(&json!("pid")));
        assert_eq!(required.contains(&json!("window_id")), platform != Linux);
        let properties = &schema["properties"];
        assert_eq!(
            properties["tree_format"]["enum"],
            json!(["markdown", "elements", "both"])
        );
        for name in [
            "include_accessibility_tree",
            "since",
            "verbose",
            "full_output",
        ] {
            assert!(properties[name].is_object(), "{platform:?} {name}");
        }
        // Zero asks for the native resolution.
        assert_eq!(properties["max_image_dimension"]["minimum"], 0);
        let timeout = &properties["capture_timeout_ms"];
        assert_eq!(timeout.is_object(), platform == Macos);
        if platform == Macos {
            let bounds = ["type", "minimum", "maximum", "default"].map(|key| &timeout[key]);
            assert_eq!(json!(bounds), json!(["integer", 500, 30_000, 5_000]));
        }
    }
}

#[test]
fn a_click_advertises_its_capture_and_delivery_modes() {
    for platform in [Linux, Windows, Macos] {
        let schema = Click.definition(platform).input_schema;
        let capture = &schema["properties"]["capture_id"];
        assert_eq!(capture["type"], "string");
        if platform == Windows {
            assert_eq!(capture["minLength"], 1);
        }
        let mode = &schema["properties"]["delivery_mode"];
        assert_eq!(mode["enum"], json!(["background", "foreground"]));
        // The others name their default in the description only.
        assert_eq!(mode["default"] == "background", platform == Linux);
        // Lasting activation is not a way to deliver one click.
        let description = mode["description"].as_str().unwrap();
        assert!(!description.contains("bring_to_front"), "{platform:?}");
    }
}

// The live schema and the typed SDK contract must accept the same fields.
#[test]
fn desktop_schema_matches_the_typed_contract_fields() {
    let fields = |schema: &Value| -> std::collections::BTreeSet<String> {
        schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect()
    };
    let contract =
        <cua_driver_contract::GetDesktopStateInput as cua_driver_contract::ToolInput>::input_schema(
        );
    for platform in [Linux, Windows, Macos] {
        let live = Desktop.definition(platform);
        let accepted = fields(&live.input_schema);
        assert_eq!(accepted, fields(&contract), "{platform:?}");
        assert_eq!(
            live.input_schema["properties"]["display_id"],
            contract["properties"]["display_id"]
        );
        assert!(!live.input_schema["required"]
            .as_array()
            .is_some_and(|fields| fields.iter().any(|v| v == "display_id")));
        assert!(!accepted.contains("pid") && !accepted.contains("window_id"));
        assert!(live.read_only && !live.destructive && !live.idempotent && !live.open_world);
    }
}

// Windows resolves the snapshot element and tries UIA ScrollPattern before the
// window-level fallback, so the catalog must not call the token a no-op.
#[test]
fn windows_scroll_describes_the_element_token_uia_route() {
    let def = Scroll.definition(Windows);
    assert!(def.description.contains("through UIA ScrollPattern"));
    assert!(!def.description.contains("no-op"));
    assert!(def.input_schema["properties"]["element_token"].is_object());
}

// Windows press_key carries its key vocabulary only on the `key` parameter, so
// every canonical non-modifier name accepted by key_name_to_vk must stay listed
// inline instead of pointing at a removed tool-description section.
#[test]
fn windows_press_key_lists_canonical_key_vocabulary() {
    let def = PressKey.definition(Windows);
    let key_desc = def.input_schema["properties"]["key"]["description"]
        .as_str()
        .expect("Windows press_key key description");
    let tokens: Vec<&str> = key_desc
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .filter(|token| !token.is_empty())
        .collect();
    for key in [
        "return",
        "enter",
        "tab",
        "escape",
        "backspace",
        "up",
        "down",
        "left",
        "right",
        "space",
        "delete",
        "insert",
        "home",
        "end",
        "pageup",
        "pagedown",
        "capslock",
        "numlock",
        "f1-f12",
        "letter",
        "digit",
    ] {
        assert!(
            tokens.contains(&key),
            "Windows press_key key description omits {key:?}: {key_desc}"
        );
    }
    assert!(!key_desc.contains("see the Key vocabulary"));
}

#[test]
fn linux_bring_to_front_warns_activation_does_not_bind_later_input() {
    let def = Activate.definition(Linux);
    assert_eq!(def.name, "bring_to_front");
    assert!(def.description.contains("does not bind subsequent input"));
    assert!(!def.description.contains("so subsequent input lands on it"));
}

#[test]
fn hover_describes_what_each_platform_does_with_the_real_pointer() {
    for platform in [Linux, Macos, Windows] {
        let hover = Hover.definition(platform);
        assert_eq!(hover.input_schema["required"], json!(["x", "y"]));
        assert!(hover.description.contains("without pressing a button"));
        assert!(hover.description.contains("tooltips"));
        assert!(!hover.destructive && hover.idempotent);
        let properties = &hover.input_schema["properties"];
        assert_eq!(properties["dwell_ms"].is_object(), platform == Linux);
        assert_eq!(properties["cursor_id"].is_object(), platform == Linux);
        assert!(properties.get("button").is_none());

        let click = Click.definition(platform);
        assert_eq!(
            click.input_schema["properties"]["button"]["enum"],
            json!(["left", "right", "middle"])
        );
        assert!(click.input_schema["properties"].get("dwell_ms").is_none());
    }
    // Only macOS moves the real pointer for a foreground window target.
    let delivery = |platform| {
        Hover.definition(platform).input_schema["properties"]["delivery_mode"]["description"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert!(delivery(Macos).contains("moves the real pointer to that window point"));
    assert!(delivery(Linux).contains("does not move the real pointer"));
    assert!(delivery(Windows).contains("in either mode"));
}

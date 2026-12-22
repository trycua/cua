// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background mouse injection via PostMessage.
//!
//! All clicks target the **deepest child** HWND at the click point
//! (via ChildWindowFromPointEx), so the message never reaches the top-level
//! chrome that would call SetForegroundWindow in response to WM_LBUTTONDOWN.

use anyhow::{anyhow, bail, Result};
use cua_driver_core::desktop_state::{desktop, Dispatch};
use std::thread::sleep;
use std::time::Duration;
use windows::core::{Error, Owned};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient};
use windows::Win32::System::Diagnostics::Debug::{self, GetThreadContext, CONTEXT};
use windows::Win32::System::Threading;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEINPUT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ChildWindowFromPointEx, GetAncestor, GetClassLongPtrW, GetClipCursor, GetCursorPos,
    GetForegroundWindow, GetSystemMetrics, GetWindowLongPtrW, IsWindow, PostMessageW, SetCursorPos,
    SetWindowPos, WindowFromPoint, CS_DBLCLKS, CWP_SKIPDISABLED, CWP_SKIPINVISIBLE,
    CWP_SKIPTRANSPARENT, GA_ROOT, GCL_STYLE, GWL_EXSTYLE, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST,
    SM_CXDRAG, SM_CXVIRTUALSCREEN, SM_CYDRAG, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDBLCLK, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE, WM_RBUTTONDBLCLK,
    WM_RBUTTONDOWN, WM_RBUTTONUP, WS_EX_TOPMOST,
};

const MK_LBUTTON: u32 = 0x0001;
const MK_MBUTTON: u32 = 0x0010;
const MK_RBUTTON: u32 = 0x0002;

const CLICK_DELAY_MS: u64 = 35;

#[repr(C, align(16))]
struct AlignedContext(CONTEXT);

struct SuspendedThread(Owned<HANDLE>);

impl SuspendedThread {
    fn suspend(hwnd: HWND) -> windows::core::Result<Option<Self>> {
        let thread_id = unsafe { crate::input::GetWindowThreadProcessId(hwnd, None) };
        if thread_id == 0 || thread_id == unsafe { Threading::GetCurrentThreadId() } {
            return Ok(None);
        }
        let access = Threading::THREAD_SUSPEND_RESUME | Threading::THREAD_GET_CONTEXT;
        let Ok(handle) = (unsafe { Threading::OpenThread(access, false, thread_id) }) else {
            return Ok(None);
        };
        let handle = unsafe { Owned::new(handle) };
        if unsafe { Threading::SuspendThread(*handle) } == u32::MAX {
            return Ok(None);
        }
        let suspended = Self(handle);
        let mut context = AlignedContext(CONTEXT::default());
        #[cfg(target_arch = "x86_64")]
        {
            context.0.ContextFlags = Debug::CONTEXT_CONTROL_AMD64;
        }
        #[cfg(target_arch = "aarch64")]
        {
            context.0.ContextFlags = Debug::CONTEXT_CONTROL_ARM64;
        }
        if unsafe { GetThreadContext(*suspended.0, &mut context.0) }.is_err() {
            suspended.resume()?;
            return Ok(None);
        }
        Ok(Some(suspended))
    }

    fn resume(self) -> windows::core::Result<()> {
        if unsafe { Threading::ResumeThread(*self.0) } == u32::MAX {
            return Err(Error::from_win32());
        }
        drop(unsafe { std::ptr::read(&std::mem::ManuallyDrop::new(self).0) });
        Ok(())
    }
}

impl Drop for SuspendedThread {
    fn drop(&mut self) {
        unsafe { Threading::ResumeThread(*self.0) };
    }
}

fn posted_press_message(down: u32, double: u32, click_index: usize, wants_double: bool) -> u32 {
    if wants_double && click_index % 2 == 1 {
        double
    } else {
        down
    }
}

/// Walk from `root` down to the deepest visible child that contains
/// `screen_pt`.
///
/// Posting to the deepest child avoids the top-level window responding to
/// WM_LBUTTONDOWN by activating itself (focus-steal).
fn deepest_child(root: HWND, screen_pt: POINT) -> (HWND, POINT) {
    let mut current = root;
    for _ in 0..16 {
        let mut client = screen_pt;
        unsafe {
            let _ = ScreenToClient(current, &mut client);
        }
        let child = unsafe {
            ChildWindowFromPointEx(
                current,
                client,
                CWP_SKIPINVISIBLE | CWP_SKIPDISABLED | CWP_SKIPTRANSPARENT,
            )
        };
        // No deeper child, or same window, or outside root's subtree.
        if child.is_invalid() || child == current {
            break;
        }
        // Verify the child is actually a descendant of root.
        let is_child = unsafe { windows::Win32::UI::WindowsAndMessaging::IsChild(root, child) };
        if !is_child.as_bool() && child != root {
            break;
        }
        current = child;
    }
    // Return child-local client coordinates for `current`.
    let mut client = screen_pt;
    unsafe {
        let _ = ScreenToClient(current, &mut client);
    }
    (current, client)
}

/// The native recipient at a screen point inside the requested window.
/// Resolve the window's own subtree even when another app is in front.
pub(crate) fn child_at(root: u64, x: i32, y: i32) -> u64 {
    let (hit, _) = deepest_child(HWND(root as *mut _), POINT { x, y });
    hit.0 as u64
}

/// The recipient of a planned click on the verified window image. This is
/// only a veto. It never selects a target or grants permission to send input.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ClickAnchor {
    pid: u32,
    window: u64,
    point: (i32, i32),
    child: u64,
}

tokio::task_local! {
    static CLICK_ANCHOR: ClickAnchor;
}

impl ClickAnchor {
    /// Use the same crop origin and uniform screenshot scale as the SDK's
    /// bitmap click path. Truncate the offsets before adding a signed origin.
    pub fn bind(
        pid: u32,
        window: u64,
        bounds: &cua_driver_contract::WindowBounds,
        image_width: u64,
        [x, y]: [u32; 2],
    ) -> Result<Self> {
        if pid == 0 || crate::win32::window_owner_pid(window) != Some(pid) {
            bail!("click target window changed");
        }
        if image_width == 0 || bounds.width <= 0.0 || bounds.height <= 0.0 {
            bail!("invalid click frame");
        }
        let scale = bounds.width / image_width as f64;
        let point = (
            (bounds.x + (f64::from(x) * scale).trunc()) as i32,
            (bounds.y + (f64::from(y) * scale).trunc()) as i32,
        );
        Ok(Self {
            pid,
            window,
            point,
            child: child_at(window, point.0, point.1),
        })
    }

    /// Limit the expectation to this embedded SDK dispatch. It is never
    /// serialized into tool arguments or shared with another caller.
    pub async fn scope<F: std::future::Future>(anchor: Option<Self>, dispatch: F) -> F::Output {
        match anchor {
            Some(anchor) => CLICK_ANCHOR.scope(anchor, dispatch).await,
            None => dispatch.await,
        }
    }

    /// Preserve this opaque expectation when moving an embedded operation
    /// onto the SDK's executor. Tokio task locals do not cross a spawn.
    pub fn current() -> Option<Self> {
        CLICK_ANCHOR.try_with(|expected| *expected).ok()
    }

    pub(crate) fn matches(pid: u32, window: u64, point: (i32, i32), child: u64) -> bool {
        let current = Self {
            pid,
            window,
            point,
            child,
        };
        Self::current().is_none_or(|expected| expected == current)
    }
}

/// Check the target's own child stack even before foreground activation.
/// A native control may contain the hit (e.g. an edit inside a combo), but
/// a sibling covering its old center must never receive an element click.
pub(crate) fn hits_control(root: u64, control: u64, x: i32, y: i32) -> bool {
    let expected = HWND(control as *mut _);
    let hit = HWND(child_at(root, x, y) as *mut _);
    hit == expected
        || unsafe { windows::Win32::UI::WindowsAndMessaging::IsChild(expected, hit) }.as_bool()
}

/// Post a click at **client-area** coordinates of `root_hwnd`.
///
/// Resolves to the deepest child HWND at the click point before posting,
/// so top-level browser/chrome windows don't activate in response.
pub fn post_click(root: u64, x: i32, y: i32, count: usize, button: &str) -> Result<()> {
    let root_hwnd = HWND(root as *mut _);

    // Convert root-local client → screen.
    let mut screen_pt = POINT { x, y };
    unsafe {
        let _ = ClientToScreen(root_hwnd, &mut screen_pt);
    }

    // Find deepest child and its local client coordinates.
    let (target, client) = deepest_child(root_hwnd, screen_pt);

    post_click_on(target, client.x, client.y, count, button)
}

/// Post a click at **screen** coordinates, resolving the deepest child of
/// `root_hwnd` at that point.  Call this when you already have screen coords.
pub fn post_click_screen(root: u64, sx: i32, sy: i32, count: usize, button: &str) -> Result<()> {
    let root_hwnd = HWND(root as *mut _);
    let screen_pt = POINT { x: sx, y: sy };
    let (target, client) = deepest_child(root_hwnd, screen_pt);
    post_click_on(target, client.x, client.y, count, button)
}

/// Internal: post click messages to `hwnd` using its own client coordinates.
fn post_click_on(hwnd: HWND, x: i32, y: i32, count: usize, button: &str) -> Result<()> {
    // UIPI check — Medium-IL daemon → High-IL target silently drops mouse
    // messages just like keyboard ones. Surface an actionable error before
    // PostMessage returns its misleading TRUE. See post_message_blocked_by_uipi.
    if let Some(msg) = crate::input::post_message_blocked_by_uipi(hwnd.0 as u64) {
        anyhow::bail!(msg);
    }

    let (down_msg, double_msg, up_msg, mk_flag) = match button {
        "right" => (WM_RBUTTONDOWN, WM_RBUTTONDBLCLK, WM_RBUTTONUP, MK_RBUTTON),
        "middle" => (WM_MBUTTONDOWN, WM_MBUTTONDBLCLK, WM_MBUTTONUP, MK_MBUTTON),
        _ => (WM_LBUTTONDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONUP, MK_LBUTTON),
    };
    let lparam = make_lparam(x, y);
    let wdown = WPARAM(mk_flag as usize);
    let wup = WPARAM(0);
    let wants_double = unsafe { (GetClassLongPtrW(hwnd, GCL_STYLE) as u32 & CS_DBLCLKS.0) != 0 };
    let prev_fg = unsafe { GetForegroundWindow() };
    let target_root = unsafe {
        let root = GetAncestor(hwnd, GA_ROOT);
        if root.0.is_null() {
            hwnd
        } else {
            root
        }
    };

    // Posted pointer messages are normally non-activating, but WebView hosts can
    // call SetForegroundWindow from their event handlers. Keep the top-level
    // categorically non-activatable until the complete burst has settled.
    let _worker = crate::focus::pointer(target_root, prev_fg, false)?;
    let _noact = crate::input::NoActivateGuard::arm(hwnd);
    let unavailable = |error: Error| anyhow!("target thread: {error}");
    for i in 0..count {
        let press_msg = posted_press_message(down_msg, double_msg, i, wants_double);
        if let Err(error) = Dispatch::current().admit() {
            let target_alive = unsafe { IsWindow(Some(hwnd)).as_bool() };
            let fg_id = unsafe { GetForegroundWindow().0 as u64 };
            let snapshot = desktop().snapshot();
            let snapshot_focus_id = snapshot.focus.map(|w| w.id);
            let menu_open = snapshot.menu.is_some();
            if !(i > 0
                && crate::focus::allow_target_self_activated_followup(
                    &error,
                    target_alive,
                    fg_id,
                    snapshot_focus_id,
                    target_root.0 as u64,
                    prev_fg.0 as u64,
                    menu_open,
                ))
            {
                if i > 0 {
                    tracing::warn!(
                        click_index = i,
                        target_alive,
                        fg_id,
                        ?snapshot_focus_id,
                        target_root = target_root.0 as u64,
                        prev_fg = prev_fg.0 as u64,
                        menu_open,
                        %error,
                        "post_click_on aborting follow-up click"
                    );
                }
                return Err(error);
            }
        }
        let suspended = SuspendedThread::suspend(hwnd).map_err(unavailable)?;
        let posted = unsafe {
            // WM_MOUSEMOVE first so hover state is correct before the click.
            PostMessageW(Some(hwnd), WM_MOUSEMOVE, WPARAM(0), lparam)
                // Win32 controls do not infer a double-click from two posted DOWN
                // messages. The second press must use WM_*BUTTONDBLCLK.
                .and_then(|()| PostMessageW(Some(hwnd), press_msg, wdown, lparam))
                .and_then(|()| PostMessageW(Some(hwnd), up_msg, wup, lparam))
        };
        if let Some(suspended) = suspended {
            suspended.resume().map_err(unavailable)?;
        }
        posted?;
        if i + 1 < count {
            sleep(Duration::from_millis(80));
        }
    }
    // Keep NOACTIVATE through a target repaint or the original short
    // queue grace. The shared guard alone may restore a late activation.
    let before = desktop().snapshot();
    desktop().until(std::time::Instant::now() + Duration::from_millis(50), |s| {
        (s.focus_epoch != before.focus_epoch
            || s.paint
                .is_some_and(|(w, seq)| w == target_root.0 as u64 && seq > before.sequence))
        .then_some(())
    });
    Ok(())
}

/// Post a press-drag-release gesture via PostMessage.
///
/// Coordinates are root-hwnd client-area relative.
#[allow(clippy::too_many_arguments)]
pub fn post_drag(
    hwnd: u64,
    from_x: i32,
    from_y: i32,
    to_x: i32,
    to_y: i32,
    duration_ms: u64,
    steps: usize,
    button: &str,
) -> Result<()> {
    let root = HWND(hwnd as *mut _);
    post_drag_on(
        root,
        root,
        POINT {
            x: from_x,
            y: from_y,
        },
        POINT { x: to_x, y: to_y },
        duration_ms,
        steps,
        button,
    )
}

/// Press-drag-release via PostMessage, resolving the **deepest child** at the
/// drag-start screen point and posting in that child's client coordinates.
///
/// `post_drag` (above) posts to the top-level frame, so a child-windowed
/// control (a WinForms `Panel`, a Win32 child canvas, …) never sees the drag —
/// the frame gets messages over a region it doesn't own and ignores them. This
/// variant mirrors `post_click`: it hit-tests down to the deepest descendant
/// under the start point and targets that HWND for the whole gesture (a drag
/// stays within one control), with each point converted to the child's own
/// client space. Endpoints are given in **screen** coordinates.
#[allow(clippy::too_many_arguments)]
pub fn post_drag_screen(
    root: u64,
    sx_from: i32,
    sy_from: i32,
    sx_to: i32,
    sy_to: i32,
    duration_ms: u64,
    steps: usize,
    button: &str,
) -> Result<()> {
    let root_hwnd = HWND(root as *mut _);
    let (target, c_from) = deepest_child(
        root_hwnd,
        POINT {
            x: sx_from,
            y: sy_from,
        },
    );
    let mut c_to = POINT { x: sx_to, y: sy_to };
    unsafe {
        let _ = ScreenToClient(target, &mut c_to);
    }
    if let Some(msg) = crate::input::post_message_blocked_by_uipi(target.0 as u64) {
        anyhow::bail!(msg);
    }
    post_drag_on(root_hwnd, target, c_from, c_to, duration_ms, steps, button)
}

fn post_drag_on(
    root: HWND,
    target: HWND,
    from: POINT,
    to: POINT,
    duration_ms: u64,
    steps: usize,
    button: &str,
) -> Result<()> {
    let _worker = crate::focus::pointer(root, unsafe { GetForegroundWindow() }, false)?;
    let (down, up, flag) = match button {
        "right" => (WM_RBUTTONDOWN, WM_RBUTTONUP, MK_RBUTTON),
        "middle" => (WM_MBUTTONDOWN, WM_MBUTTONUP, MK_MBUTTON),
        _ => (WM_LBUTTONDOWN, WM_LBUTTONUP, MK_LBUTTON),
    };
    let dispatch = Dispatch::current();
    let post = |msg, flags, pos| unsafe { PostMessageW(Some(target), msg, WPARAM(flags), pos) };
    let mut last = make_lparam(from.x, from.y);
    dispatch.admit()?;
    post(WM_MOUSEMOVE, 0, last)?;
    post(down, flag as usize, last)?;
    let steps = steps.max(1);
    let result = (|| -> Result<()> {
        sleep(Duration::from_millis(CLICK_DELAY_MS));
        for i in 1..=steps {
            let t = i as f64 / steps as f64;
            let point = make_lparam(
                from.x + ((to.x - from.x) as f64 * t).round() as i32,
                from.y + ((to.y - from.y) as f64 * t).round() as i32,
            );
            dispatch.admit()?;
            post(WM_MOUSEMOVE, flag as usize, point)?;
            last = point;
            sleep(Duration::from_millis(duration_ms / steps as u64));
        }
        Ok(())
    })();
    post(up, 0, last)?;
    result
}

/// Pack two 16-bit integers into a LPARAM (low word = x, high word = y).
///
/// Delegates the bit-math to [`crate::lparam::pack_xy`] so the
/// receiver-side `GET_X_LPARAM` / `GET_Y_LPARAM` sign-extension contract is
/// covered by cross-platform unit tests (see #1979's audit: the PostMessage
/// path packing was a suspect for the multi-monitor wrong-screen symptom,
/// turned out to be correct, and now has regression coverage).
///
/// On the (currently unreachable) out-of-range path we log + clamp rather
/// than panic — every existing call site passes post-`ScreenToClient`
/// window-local coords that fit in `i16` by construction, but if a future
/// caller passes a raw screen coord on a >32k-px virtual desktop, clamping
/// is at least visible in the log instead of silently wrapping.
fn make_lparam(x: i32, y: i32) -> LPARAM {
    match crate::lparam::pack_xy(x, y) {
        Ok(packed) => LPARAM(packed as isize),
        Err(err) => {
            tracing::warn!(
                target: "click",
                "make_lparam: {err}; clamping to i16 range. \
                 If you see this, the caller is passing non-window-local coords."
            );
            let clamp = |v: i32| v.clamp(i16::MIN as i32, i16::MAX as i32);
            let cx = clamp(x);
            let cy = clamp(y);
            let packed =
                crate::lparam::pack_xy(cx, cy).expect("clamped values always fit in i16 range");
            LPARAM(packed as isize)
        }
    }
}

/// Returns `true` when `hwnd` is a top-level frame of a Chromium-based browser
/// — Edge, Chrome, Brave, Vivaldi, Opera, Chromium, Arc, Thorium, Iridium,
/// Yandex, or any other Chromium-derivative. Matches by window class name,
/// which is stable across versions and consistent across Chromium forks.
///
/// Chromium uses the window class `Chrome_WidgetWin_1` (or `Chrome_WidgetWin_0`
/// for in-process child frames; both should be treated the same way). Electron
/// apps that embed Chromium also use this class, so Electron app coord clicks
/// will route through the SendInput path too — that's intentional, same root
/// cause (#1623).
///
/// Cheap call: one `GetClassNameW` to a 32-char buffer + a `matches!` against
/// the known prefixes. Suitable to call inline in the click dispatch hot path.
pub fn is_chromium_target_window(hwnd: u64) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;
    if hwnd == 0 {
        tracing::debug!(target: "click", "is_chromium_target_window: hwnd=0 short-circuit");
        return false;
    }
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(HWND(hwnd as *mut _), &mut buf) };
    if n <= 0 {
        tracing::debug!(
            target: "click",
            "is_chromium_target_window: GetClassNameW returned {n} for hwnd=0x{hwnd:x}"
        );
        return false;
    }
    let class_name = String::from_utf16_lossy(&buf[..n as usize]);
    // Chromium-family classes. Match by prefix because Chromium suffixes a
    // 0/1 digit; future Chromium forks may use other suffixes.
    let is_chromium = class_name.starts_with("Chrome_WidgetWin_")
        // Electron sometimes uses CefBrowserWindow or similar — be permissive.
        || class_name.starts_with("CefBrowser");
    tracing::debug!(
        target: "click",
        "is_chromium_target_window: hwnd=0x{hwnd:x} class={class_name:?} → {is_chromium}"
    );
    is_chromium
}

/// Return true when `hwnd` hosts a Chromium/WebView2 renderer child even if
/// its own top-level class is framework-specific (for example a Tauri host).
/// Keep this separate from [`is_chromium_target_window`]: embedded WebView2
/// surfaces support some UIA/top-level background routes that direct Chromium
/// frames do not, so delivery policy needs to distinguish the two shapes.
pub fn has_chromium_descendant(hwnd: u64) -> bool {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{FALSE, LPARAM, TRUE};
    use windows::Win32::UI::WindowsAndMessaging::{EnumChildWindows, GetClassNameW};

    if hwnd == 0 {
        return false;
    }
    struct Scan {
        found: bool,
    }
    unsafe extern "system" fn child_cb(child: HWND, lparam: LPARAM) -> BOOL {
        let scan = &mut *(lparam.0 as *mut Scan);
        let mut buf = [0u16; 64];
        let n = GetClassNameW(child, &mut buf);
        if n > 0 {
            let class = String::from_utf16_lossy(&buf[..n as usize]);
            if class.starts_with("Chrome_WidgetWin_") || class.starts_with("CefBrowser") {
                scan.found = true;
                return FALSE;
            }
        }
        TRUE
    }

    let mut scan = Scan { found: false };
    unsafe {
        let _ = EnumChildWindows(
            Some(HWND(hwnd as *mut _)),
            Some(child_cb),
            LPARAM(&mut scan as *mut Scan as isize),
        );
    }
    scan.found
}

/// Click at **screen** coordinates `(sx, sy)` via `SendInput` against the
/// system input queue, briefly focusing `target` so the click lands there.
///
/// Why this exists alongside `post_click_screen`: PostMessage(WM_LBUTTONDOWN)
/// to Chromium-based browsers' top-level frame HWND (or Chrome_RenderWidgetHostHWND
/// descendant) doesn't fire DOM `onclick` / `mousedown` handlers. Chromium's
/// input thread architecture requires events with `SendInput`-queue origin —
/// the same constraint that broke modifier-state hotkey delivery (#1614/#1618)
/// applies to coord clicks on Chromium content (#1623).
///
/// `SendInput` puts the synthetic mouse events on the **system input queue**,
/// where Chromium's input filter accepts them. The trade-off is a brief
/// foreground swap + visible cursor jump (mitigated by saving/restoring the
/// previous foreground HWND and previous cursor position after the click).
///
/// UIAccess constraint: `SetForegroundWindow` is restricted from non-UIAccess
/// processes when not driven by user input. The `cua-driver-uia` worker runs
/// at UIAccess integrity precisely so this restriction is lifted; outside the
/// worker, the foreground swap may silently fail and SendInput land on the
/// wrong window. Callers should funnel Chromium coord clicks through the
/// uia worker (the MCP proxy already prefers the uia pipe over the regular
/// pipe when both are running).
pub fn send_click_synthesized(
    target: u64,
    sx: i32,
    sy: i32,
    count: usize,
    button: &str,
) -> Result<()> {
    send_click_synthesized_mods(target, sx, sy, count, button, &[])
}

/// Like [`send_click_synthesized`] but HOLDS the named modifier keys
/// (cmd/shift/option/ctrl) for the duration of the click: modifier-down via
/// SendInput before the click sequence, modifier-up after. Mirrors the macOS
/// click `modifier` surface. Only this SendInput (foreground / desktop-scope)
/// path can carry modifiers — the background UIA-Invoke and PostMessage paths
/// have no keyboard state to hold them, so a `modifier` passed to a background
/// pixel/element click is necessarily ignored on those rungs.
pub fn send_click_synthesized_mods(
    target: u64,
    sx: i32,
    sy: i32,
    count: usize,
    button: &str,
    modifiers: &[&str],
) -> Result<()> {
    send_click_synthesized_mods_impl(
        target,
        sx,
        sy,
        count,
        button,
        modifiers,
        ClickMode::NonActivating,
    )
}

/// SendInput click for an explicit foreground request. Unlike the historical
/// z-order-assisted path, this activates the target and does not add
/// `WS_EX_NOACTIVATE`, so retained-mode frameworks such as WPF process the
/// system-queue pointer event. The caller owns any later foreground restore.
pub fn send_click_synthesized_active_mods(
    target: u64,
    sx: i32,
    sy: i32,
    count: usize,
    button: &str,
    modifiers: &[&str],
) -> Result<()> {
    send_click_synthesized_mods_impl(target, sx, sy, count, button, modifiers, ClickMode::Window)
}

/// Explicit desktop clicks leave the hardware cursor at the requested point.
pub fn send_click_synthesized_desktop_mods(
    target: u64,
    sx: i32,
    sy: i32,
    count: usize,
    button: &str,
    modifiers: &[&str],
) -> Result<()> {
    send_click_synthesized_mods_impl(target, sx, sy, count, button, modifiers, ClickMode::Desktop)
}

#[derive(Clone, Copy, PartialEq)]
enum ClickMode {
    NonActivating,
    Window,
    Desktop,
}

fn send_click_synthesized_mods_impl(
    target: u64,
    sx: i32,
    sy: i32,
    count: usize,
    button: &str,
    modifiers: &[&str],
    mode: ClickMode,
) -> Result<()> {
    let activate = mode != ClickMode::NonActivating;
    let target = HWND(target as *mut _);
    if target.0.is_null() {
        bail!("invalid target hwnd");
    }
    if let Some(msg) = crate::input::post_message_blocked_by_uipi(target.0 as u64) {
        // Same UIPI defense as PostMessage path — SendInput from non-UIAccess
        // would fail just as silently as PostMessage when target is at higher
        // integrity. Surface the diagnostic early.
        bail!(msg);
    }

    let (down_flag, up_flag) = match button {
        "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        _ => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
    };

    // Convert screen pixel coords to normalized absolute coords spanning the
    // virtual desktop (0..65535 across the union of all monitors). This is
    // what `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` expects.
    //
    // Without VIRTUALDESK the coords are relative to the primary monitor only;
    // multi-monitor setups would misroute. Better to always use VIRTUALDESK.
    //
    // Math lives in `crate::virtualdesk` so it can be unit-tested cross-platform
    // (no Win32 runtime required) — see issue #1979 for the negative-offset
    // multi-monitor case the tests there pin down.
    let (vd_x, vd_y) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
        )
    };
    let (vd_w, vd_h) = unsafe {
        (
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
        )
    };
    let (norm_x, norm_y) =
        crate::virtualdesk::to_virtualdesk_absolute(sx, sy, vd_x, vd_y, vd_w, vd_h);

    let move_input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: norm_x,
                dy: norm_y,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let down_input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: down_flag,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let up_input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: up_flag,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };

    unsafe {
        // Save previous foreground + cursor position so we can restore.
        let prev_fg = GetForegroundWindow();
        let mut prev_cursor = POINT::default();
        let prev_cursor_valid = GetCursorPos(&mut prev_cursor).is_ok();

        // Bring the target to the top of the VISIBLE z-order so the
        // coordinate-routed SendInput mouse click lands on it — WITHOUT stealing
        // focus. `SetWindowPos(HWND_TOPMOST, SWP_NOACTIVATE)` is **lock-free**:
        // it works from a non-UIAccess process even on a maxed foreground-lock
        // (unlike `SetForegroundWindow`, which the lock denies), and sends no
        // WM_ACTIVATE. `NoActivateGuard` then keeps the click itself from
        // activating the target. This is the macOS-aligned "front → act →
        // restore" for pointer input, done the one Windows way that doesn't
        // need UIAccess — the technique the OG GTK path used. (Keyboard
        // foreground still needs *real* focus; only pointer can be z-routed.)
        // Capture whether the target was ALREADY always-on-top so we don't strip
        // that state on restore — only demote below if WE promoted it.
        let was_topmost = (GetWindowLongPtrW(target, GWL_EXSTYLE) as u32) & WS_EX_TOPMOST.0 != 0;
        let dispatch = cua_driver_core::desktop_state::Dispatch::current();
        let reuse_foreground_guard =
            activate && dispatch.has_active_foreground_worker(target.0 as u64);
        let _worker = if mode == ClickMode::Desktop {
            anyhow::ensure!(
                crate::input::force_foreground_assisted(target).0,
                "foreground_unavailable: desktop target not active"
            );
            None
        } else if reuse_foreground_guard {
            None
        } else {
            Some(crate::focus::pointer(target, prev_fg, activate)?)
        };
        dispatch.admit()?;
        let foreground_target = if activate {
            match crate::win32::capture_foreground_target(target.0 as usize as u64) {
                Some(target) => Some(target),
                None => bail!(
                    "foreground_unavailable: exact target HWND {:?} disappeared before mouse \
                     input could be sent",
                    target.0
                ),
            }
        } else {
            None
        };
        let noactivate = (!activate).then(|| crate::input::NoActivateGuard::arm(target));
        if !activate {
            let _ = SetWindowPos(
                target,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            );
        }

        // Move the cursor so the OS hover state matches before the click; the
        // MOUSEEVENTF_MOVE input ensures Chromium's input filter sees a
        // coordinated move event.
        if mode == ClickMode::Window {
            let mut clip = RECT::default();
            let clip = GetClipCursor(&mut clip).ok().map(|()| clip);
            if cursor_clip_excludes_point(clip, sx, sy) {
                bail!(
                    "foreground_unavailable: Windows cursor clip excludes requested point ({sx}, {sy}); no mouse input was sent"
                );
            }
        }
        let _ = SetCursorPos(sx, sy);

        // Windows can clamp a successful move if the clip changes. Check
        // before pressing any modifiers. A displaced pointer may now belong
        // to the user, so leave it alone when the check fails.
        if mode == ClickMode::Window {
            let mut placed = POINT::default();
            let actual = GetCursorPos(&mut placed).ok().map(|()| placed);
            verify_window_click_position(sx, sy, actual)?;
        }

        // Hold modifier keys (ctrl/shift/alt/win) across the click — the macOS
        // `modifier` surface. Pressed via the system input queue so apps that
        // poll GetKeyState (WPF, Chromium) observe the held state, then released
        // after the click loop below.
        let (mod_downs, mod_ups) = crate::input::keyboard::modifier_hold_inputs(modifiers);
        let mut sent_ok = true;
        if !mod_downs.is_empty() {
            let sent = SendInput(&mod_downs, std::mem::size_of::<INPUT>() as i32);
            sent_ok = sent as usize == mod_downs.len();
            sleep(Duration::from_millis(5));
        }

        let count = count.max(1);
        for i in 0..count {
            if !sent_ok || dispatch.admit().is_err() {
                sent_ok = false;
                break;
            }
            // Only the move record carries absolute coordinates. Button-only
            // records act at the current pointer position; adding ABSOLUTE to
            // them can prevent retained-mode controls from seeing the press.
            let events = [move_input, down_input, up_input];
            let sent = SendInput(&events, std::mem::size_of::<INPUT>() as i32);
            if sent as usize != events.len() {
                sent_ok = false;
                break;
            }
            if i + 1 < count {
                sleep(Duration::from_millis(80));
            }
        }

        // Release any held modifiers (reverse order) before restoring z-order.
        if !mod_ups.is_empty() {
            let released = SendInput(&mod_ups, std::mem::size_of::<INPUT>() as i32);
            if released as usize != mod_ups.len() {
                // A second release attempt is safe and reduces the chance of a
                // partially inserted chord leaving system modifier state held.
                let _ = SendInput(&mod_ups, std::mem::size_of::<INPUT>() as i32);
                sent_ok = false;
            }
        }

        // Let the target process mouse-up before any cursor or z-order restore.
        // Retained-mode frameworks establish capture/focus on mouse-down and can
        // lose the click if the real cursor is warped away while those queued
        // messages are still being dispatched. A desktop click restores nothing.
        if mode == ClickMode::Window {
            // Cursor restoration can move a queued click. A repaint is
            // insufficient evidence of button-up consumption on Win32.
            sleep(Duration::from_millis(120));
        }
        if !was_topmost && !activate {
            let _ = SetWindowPos(
                target,
                Some(HWND_NOTOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            );
        }
        if !activate {
            if !prev_fg.0.is_null() && prev_fg != target {
                let _ = SetWindowPos(
                    prev_fg,
                    Some(HWND_TOP),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                );
            }
            if prev_cursor_valid {
                let _ = SetCursorPos(prev_cursor.x, prev_cursor.y);
            }
        } else if mode == ClickMode::Window && prev_cursor_valid {
            // Restore our injected movement, but leave a later user/app move alone.
            let mut current_cursor = POINT::default();
            if GetCursorPos(&mut current_cursor).is_ok()
                && cursor_still_at_injected_click(current_cursor.x, current_cursor.y, sx, sy)
            {
                let _ = SetCursorPos(prev_cursor.x, prev_cursor.y);
            }
        }
        drop(noactivate);
        if !sent_ok {
            bail!(
                "SendInput inserted fewer modifier or mouse events than expected for the \
                 foreground click."
            );
        }
        if activate {
            let actual = GetForegroundWindow();
            if !crate::win32::foreground_after_click_matches(
                foreground_target.expect("foreground target captured before input"),
                actual.0 as usize as u64,
            ) {
                bail!(
                    "foreground_unavailable: exact target HWND {:?} or a verified same-process \
                     post-action window was not foreground after the click \
                     (actual foreground HWND {:?})",
                    target.0,
                    actual.0
                );
            }
        }
    }

    Ok(())
}

fn verify_window_click_position(sx: i32, sy: i32, actual: Option<POINT>) -> Result<()> {
    if !actual.is_some_and(|p| p.x == sx && p.y == sy) {
        bail!(
            "foreground_unavailable: could not verify cursor placement at ({sx}, {sy}); \
             no mouse buttons or modifiers were sent"
        );
    }
    Ok(())
}

fn cursor_still_at_injected_click(x: i32, y: i32, click_x: i32, click_y: i32) -> bool {
    x.abs_diff(click_x) <= 2 && y.abs_diff(click_y) <= 2
}

fn cursor_clip_excludes_point(clip: Option<RECT>, x: i32, y: i32) -> bool {
    let Some(clip) = clip else {
        return false;
    };
    if clip.left >= clip.right || clip.top >= clip.bottom {
        return false;
    }
    x < clip.left || x >= clip.right || y < clip.top || y >= clip.bottom
}

/// Press-hold-move-release drag via `SendInput`, used by the `drag` tool's
/// `scope:"desktop"` path, which intentionally acts on whatever is visible at
/// the screen coordinates.
///
/// Why a SendInput drag is needed at all: the PostMessage drag path posts
/// `WM_LBUTTONDOWN` + `WM_MOUSEMOVE`s + `WM_LBUTTONUP` to the target HWND.
/// PostMessage does NOT update the per-thread keyboard state that
/// `GetKeyState(VK_LBUTTON)` reads, so frameworks that poll the button-held
/// state during their drag handler (WPF's Thumb.IsDragging logic does this
/// via Mouse.LeftButton, which polls GetKeyState) never observe the button
/// as down and the drag is a no-op. SendInput goes through the system
/// input queue and DOES update GetKeyState, so a WPF Slider thumb actually
/// tracks the drag.
///
/// `modifiers` (ctrl/shift/alt/win) are held through the system input queue
/// from before the press until after the release, so targets that read live
/// key state (WPF `Keyboard.Modifiers`, Excel's Ctrl-drag copy) see a
/// modified drag.
///
/// Same UIAccess constraints as [`send_click_synthesized`] — the
/// `SetForegroundWindow` swap is rejected from non-UIAccess processes
/// when foreground-lock is active; route through `cua-driver-uia.exe`
/// for reliable operation.
#[allow(clippy::too_many_arguments)]
pub fn send_drag_synthesized(
    target: u64,
    sx_from: i32,
    sy_from: i32,
    sx_to: i32,
    sy_to: i32,
    duration_ms: u64,
    steps: usize,
    button: &str,
    modifiers: &[&str],
) -> Result<()> {
    send_drag_synthesized_impl(
        target,
        sx_from,
        sy_from,
        sx_to,
        sy_to,
        duration_ms,
        steps,
        button,
        modifiers,
        false,
    )
}

/// SendInput drag for an explicit window-targeted foreground request.
///
/// The drag is coordinate-routed: Windows delivers it to whatever window is
/// under the pointer. The z-order-only raise used by the desktop path can
/// silently fail to expose the target, and the whole stroke then lands in the
/// window covering it. Like [`send_click_synthesized_active_mods`], this path
/// activates the target instead, and it hit-tests the start point before the
/// button goes down. When Windows refuses the activation, or another window
/// still owns the start point, it returns `foreground_unavailable` without
/// sending any mouse input. The caller owns any later foreground restore.
/// `modifiers` are held as in [`send_drag_synthesized`].
#[allow(clippy::too_many_arguments)]
pub fn send_drag_synthesized_active(
    target: u64,
    sx_from: i32,
    sy_from: i32,
    sx_to: i32,
    sy_to: i32,
    duration_ms: u64,
    steps: usize,
    button: &str,
    modifiers: &[&str],
) -> Result<()> {
    send_drag_synthesized_impl(
        target,
        sx_from,
        sy_from,
        sx_to,
        sy_to,
        duration_ms,
        steps,
        button,
        modifiers,
        true,
    )
}

/// How long the active drag waits for the activated target to own its start
/// point. Activation reorders windows synchronously in the common case; the
/// short poll covers targets whose activation is still settling.
const DRAG_START_HIT_TEST_TIMEOUT: Duration = Duration::from_millis(150);

#[allow(clippy::too_many_arguments)]
fn send_drag_synthesized_impl(
    target: u64,
    sx_from: i32,
    sy_from: i32,
    sx_to: i32,
    sy_to: i32,
    duration_ms: u64,
    steps: usize,
    button: &str,
    modifiers: &[&str],
    activate: bool,
) -> Result<()> {
    let target = HWND(target as *mut _);
    if target.0.is_null() {
        bail!("invalid target hwnd");
    }
    if let Some(msg) = crate::input::post_message_blocked_by_uipi(target.0 as u64) {
        bail!(msg);
    }

    let (down_flag, up_flag) = match button {
        "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        _ => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
    };
    let (mod_downs, mod_ups) = crate::input::keyboard::modifier_hold_inputs(modifiers);

    let (vd_x, vd_y, vd_w, vd_h) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
        )
    };
    // Same VIRTUALDESK normalization as `send_click_synthesized`; see
    // `crate::virtualdesk` for the math + the cross-platform unit tests.
    let norm = |sx: i32, sy: i32| -> (i32, i32) {
        crate::virtualdesk::to_virtualdesk_absolute(sx, sy, vd_x, vd_y, vd_w, vd_h)
    };
    let make_input = |dx: i32, dy: i32, flags| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: flags | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };

    let steps = steps.max(1);
    let step_delay_ms = if steps > 1 {
        duration_ms / steps as u64
    } else {
        0
    };

    unsafe {
        let prev_fg = GetForegroundWindow();
        let mut prev_cursor = POINT::default();
        let _ = GetCursorPos(&mut prev_cursor);
        // Capture whether the target was ALREADY always-on-top so we only demote
        // below if WE promoted it (else we'd strip a legitimate topmost window).
        let was_topmost = (GetWindowLongPtrW(target, GWL_EXSTYLE) as u32) & WS_EX_TOPMOST.0 != 0;

        // Undo the desktop path's z-order raise and put the user's cursor back.
        // The active path leaves z-order alone; its caller restores foreground.
        // The cursor stays put when the release is unconfirmed: moving a cursor
        // whose button may still be held would continue the drag.
        let restore = |move_cursor: bool| {
            if !activate {
                if !was_topmost {
                    let _ = SetWindowPos(
                        target,
                        Some(HWND_NOTOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                    );
                }
                if !prev_fg.0.is_null() && prev_fg != target {
                    let _ = SetWindowPos(
                        prev_fg,
                        Some(HWND_TOP),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                    );
                }
            }
            if move_cursor {
                let _ = SetCursorPos(prev_cursor.x, prev_cursor.y);
            }
        };

        let _worker = crate::focus::pointer(target, prev_fg, activate)?;
        let dispatch = cua_driver_core::desktop_state::Dispatch::current();
        dispatch.admit()?;
        let noactivate = if activate {
            None
        } else {
            // Lock-free z-order raise (no focus steal) so the coordinate-routed
            // drag lands on the target — same technique as send_click_synthesized.
            // SetForegroundWindow is lock-denied without UIAccess and isn't needed
            // for pointer input; NoActivateGuard keeps the press from activating it.
            let guard = crate::input::NoActivateGuard::arm(target);
            let _ = SetWindowPos(
                target,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            );
            Some(guard)
        };

        // A coordinate-routed press goes to whichever window owns the start
        // point. Refuse before the button goes down unless that is the target.
        if activate {
            let deadline = std::time::Instant::now() + DRAG_START_HIT_TEST_TIMEOUT;
            while !crate::input::inject::target_visible_at_point(target, sx_from, sy_from) {
                if std::time::Instant::now() >= deadline {
                    let owner = WindowFromPoint(POINT {
                        x: sx_from,
                        y: sy_from,
                    });
                    bail!(
                        "foreground_unavailable: the drag start ({sx_from},{sy_from}) is covered \
                         by HWND {:?}, not target HWND {:?}; no mouse input was sent",
                        GetAncestor(owner, GA_ROOT).0,
                        target.0
                    );
                }
                sleep(Duration::from_millis(15));
            }
        }

        // Release the held modifiers, retrying once like the click path so a
        // partially inserted release does not leave system key state held.
        let release_modifiers = || {
            let size = std::mem::size_of::<INPUT>() as i32;
            mod_ups.is_empty()
                || SendInput(&mod_ups, size) as usize == mod_ups.len()
                || SendInput(&mod_ups, size) as usize == mod_ups.len()
        };

        // 0. Hold the modifiers before the press.
        if !mod_downs.is_empty() {
            let sent = SendInput(&mod_downs, std::mem::size_of::<INPUT>() as i32);
            if sent as usize != mod_downs.len() {
                let _ = release_modifiers();
                restore(true);
                drop(noactivate);
                bail!(
                    "SendInput inserted {sent}/{} modifier key presses; no mouse input was sent",
                    mod_downs.len()
                );
            }
            sleep(Duration::from_millis(5));
        }

        // 1. Move + press at the start of the drag. The pointer is moved by
        //    the absolute MOUSEEVENTF_MOVE alone, never by SetCursorPos:
        //    SetCursorPos repositions the cursor outside the pointer input
        //    stack, so the following SendInput move has no delta and Windows
        //    drops it. WinUI 3 content reads only that pointer stream
        //    (WM_POINTERUPDATE), so a SetCursorPos-led drag reaches it as a
        //    press and a release with no motion in between.
        let (nfx, nfy) = norm(sx_from, sy_from);
        let prelude = [
            make_input(nfx, nfy, MOUSEEVENTF_MOVE),
            make_input(nfx, nfy, down_flag),
        ];
        if let Err(error) = dispatch.admit() {
            let _ = release_modifiers();
            restore(true);
            return Err(error);
        }
        let sent = SendInput(&prelude, std::mem::size_of::<INPUT>() as i32);
        if sent as usize != prelude.len() {
            // Records insert in order, so a short prelude never pressed the button.
            let _ = release_modifiers();
            restore(true);
            drop(noactivate);
            bail!(
                "SendInput drag-prelude inserted {sent}/{} events",
                prelude.len()
            );
        }

        // 2. Walk the path with absolute MOUSEEVENTF_MOVE events only. Each
        //    one moves the visible cursor and goes through the system input
        //    queue, so WPF's drag handler sees the button held (GetKeyState)
        //    and WinUI 3 receives a pointer update per step. Do not "correct"
        //    the cursor with SetCursorPos between steps: SendInput is
        //    processed asynchronously, and a SetCursorPos that lands first
        //    turns the queued move into a dropped zero-delta move.
        let drag_threshold = (
            GetSystemMetrics(SM_CXDRAG).max(1),
            GetSystemMetrics(SM_CYDRAG).max(1),
        );
        let path = drag_path((sx_from, sy_from), (sx_to, sy_to), steps, drag_threshold);
        let mut moves_ok = true;
        let mut cursor_at = (sx_from, sy_from);
        for (x, y) in path {
            if dispatch.admit().is_err() {
                moves_ok = false;
                break;
            }
            let (nx, ny) = norm(x, y);
            cursor_at = (x, y);
            let mv = [make_input(nx, ny, MOUSEEVENTF_MOVE)];
            if SendInput(&mv, std::mem::size_of::<INPUT>() as i32) != 1 {
                moves_ok = false;
                break;
            }
            if step_delay_ms > 0 {
                sleep(Duration::from_millis(step_delay_ms));
            }
        }

        // 3. Release at the end. The button is held at this point, so always
        //    attempt the release. A second attempt is a best-effort recovery;
        //    when it lands, the drag completed normally.
        let (ntx, nty) = norm(sx_to, sy_to);
        let release = [make_input(ntx, nty, up_flag)];
        let released = SendInput(&release, std::mem::size_of::<INPUT>() as i32) == 1
            || SendInput(&release, std::mem::size_of::<INPUT>() as i32) == 1;

        // Brief settle, so a target that samples live key state while handling
        // the button release still sees the modifiers held. Then release them
        // and restore z-order (demote target, restack user's window — no
        // activation) and the cursor.
        sleep(Duration::from_millis(40));
        let modifiers_released = release_modifiers();
        restore(released);
        drop(noactivate);

        if !released {
            let (cx, cy) = cursor_at;
            bail!(
                "SendInput did not insert the drag's button release after a retry; the \
                 button may still be held at screen ({cx},{cy}), so the cursor was left there."
            );
        }
        if !modifiers_released {
            bail!(
                "SendInput did not insert the drag's modifier key releases after a retry; \
                 modifier keys may still be held."
            );
        }
        if !moves_ok {
            bail!("SendInput inserted fewer drag moves than expected; the button was released.");
        }
    }

    Ok(())
}

/// Screen points a SendInput drag moves through after the button press.
///
/// Returns the `steps` evenly spaced points from `from` (exclusive) to `to`
/// (inclusive). When the first point is still inside the system drag rectangle
/// (`threshold` = `SM_CXDRAG`/`SM_CYDRAG`) and a lead point just past that
/// rectangle lies strictly before `to`, starts with that lead point and appends
/// only subsequent evenly spaced points strictly past it (skipping consecutive
/// duplicates), so drag recognition starts on the first move without jogging
/// backward or repeating points, while still ending at `to`. A drag too short
/// to leave the rectangle gets no lead point.
fn drag_path(
    from: (i32, i32),
    to: (i32, i32),
    steps: usize,
    threshold: (i32, i32),
) -> Vec<(i32, i32)> {
    let steps = steps.max(1);
    let (dx, dy) = (
        f64::from(to.0) - f64::from(from.0),
        f64::from(to.1) - f64::from(from.1),
    );
    let at = |t: f64| {
        (
            (f64::from(from.0) + dx * t).round() as i32,
            (f64::from(from.1) + dy * t).round() as i32,
        )
    };
    let outside = |(x, y): (i32, i32)| {
        (f64::from(x) - f64::from(from.0)).abs() > f64::from(threshold.0)
            || (f64::from(y) - f64::from(from.1)).abs() > f64::from(threshold.1)
    };
    let lead = if outside(at(1.0 / steps as f64)) {
        None
    } else {
        // Smallest fraction of the path that leaves the drag rectangle on
        // either axis.
        let fraction = [(dx, threshold.0), (dy, threshold.1)]
            .into_iter()
            .filter(|(delta, _)| *delta != 0.0)
            .map(|(delta, limit)| (f64::from(limit) + 1.0) / delta.abs())
            .fold(f64::INFINITY, f64::min);
        (fraction < 1.0).then_some(fraction)
    };
    let mut path = Vec::with_capacity(steps + 1);
    if let Some(lead) = lead {
        path.push(at(lead));
        for i in 1..=steps {
            let t = i as f64 / steps as f64;
            if t > lead {
                let point = at(t);
                if path.last().copied() != Some(point) {
                    path.push(point);
                }
            }
        }
    } else {
        path.extend((1..=steps).map(|i| at(i as f64 / steps as f64)));
    }
    path
}

/// Standard wheel notch delta. A `mouseData` value of `±WHEEL_DELTA` is one
/// detent of the physical mouse wheel.
const WHEEL_DELTA: i32 = 120;

/// Compute the `MOUSEINPUT::mouseData` value for a wheel event of `ticks`
/// detents. Positive ticks = wheel forward/up (vertical) or right (horizontal);
/// negative = down / left. `mouseData` is a `u32` field carrying a signed
/// 32-bit delta, so we compute as `i32` then bit-cast to `u32` (this is what
/// the Win32 docs mean by "the value is a multiple of WHEEL_DELTA").
///
/// Factored out of [`send_wheel_synthesized`] so the sign/magnitude encoding is
/// unit-testable without a live display / `SendInput`.
fn wheel_mouse_data(ticks: i32) -> u32 {
    (WHEEL_DELTA * ticks) as u32
}

/// Synthesize a single mouse-wheel event at screen coordinates `(sx, sy)` via
/// `SendInput`.
///
/// The OS routes wheel input to the window **under the cursor**, not the
/// foreground window, so we `SetCursorPos(sx, sy)` first to place the wheel
/// over the intended target. `ticks` encodes both magnitude and direction:
/// positive scrolls up (vertical) / right (horizontal), negative scrolls down /
/// left — matching the `MOUSEEVENTF_WHEEL` / `MOUSEEVENTF_HWHEEL` convention
/// where `mouseData = WHEEL_DELTA * ticks`.
///
/// Unlike [`send_click_synthesized`] this does NOT do a foreground swap: wheel
/// delivery follows the cursor, so positioning the cursor is sufficient. The
/// cursor is restored to its previous position afterward.
pub fn send_wheel_synthesized(sx: i32, sy: i32, ticks: i32, horizontal: bool) -> Result<()> {
    let flag = if horizontal {
        MOUSEEVENTF_HWHEEL
    } else {
        MOUSEEVENTF_WHEEL
    };
    let mouse_data = wheel_mouse_data(ticks);

    let wheel_input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: mouse_data,
                dwFlags: flag,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };

    unsafe {
        let mut prev_cursor = POINT::default();
        let _ = GetCursorPos(&mut prev_cursor);

        // Wheel routes to the window under the cursor — place it on the target.
        let _ = SetCursorPos(sx, sy);

        let events = [wheel_input];
        let sent = SendInput(&events, std::mem::size_of::<INPUT>() as i32);
        if sent as usize != events.len() {
            let _ = SetCursorPos(prev_cursor.x, prev_cursor.y);
            bail!("SendInput inserted {sent}/{} wheel events", events.len());
        }

        // Brief settle, then restore the cursor.
        sleep(Duration::from_millis(20));
        let _ = SetCursorPos(prev_cursor.x, prev_cursor.y);
    }

    Ok(())
}

/// Window-scoped `scroll` with `delivery_mode:"foreground"` (#6337): front
/// `target`, send the wheel at screen `(sx, sy)`, let it settle, then give
/// the previous foreground window back, by the rule in
/// [`crate::scroll_turn::plan`]. A refused fronting sends nothing. Once the
/// wheel is inserted the call succeeds and reports how the restore ended, so
/// a failed restore never hides a scroll that happened.
pub(crate) fn send_wheel_foreground_turn(
    target: u64,
    sx: i32,
    sy: i32,
    ticks: i32,
    horizontal: bool,
) -> Result<crate::scroll_turn::ForegroundOutcome> {
    use crate::scroll_turn::{plan, ForegroundOutcome, RestorePlan};
    use windows::Win32::UI::WindowsAndMessaging::IsWindow;

    let target = HWND(target as *mut _);
    if target.0.is_null() {
        bail!("invalid target hwnd");
    }
    if let Some(msg) = crate::input::post_message_blocked_by_uipi(target.0 as u64) {
        bail!(msg);
    }
    let root = |hwnd: HWND| -> usize {
        if hwnd.0.is_null() {
            return 0;
        }
        let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
        if root.0.is_null() {
            hwnd.0 as usize
        } else {
            root.0 as usize
        }
    };
    let previous = unsafe { GetForegroundWindow() };
    let previous_root = root(previous);
    let target_root = root(target);
    if previous_root != target_root && !unsafe { crate::input::force_foreground_assisted(target) }.0
    {
        let actual = unsafe { GetForegroundWindow() };
        bail!(
            "foreground_unavailable: Windows did not activate exact target HWND {:?} \
             (actual foreground HWND {:?}); no wheel input was sent",
            target.0,
            actual.0
        );
    }

    let sent = send_wheel_synthesized(sx, sy, ticks, horizontal);
    // The wheel is assigned to the target's queue when the system reads it;
    // let that happen before the foreground moves back.
    sleep(Duration::from_millis(120));

    let alive = !previous.0.is_null() && unsafe { IsWindow(Some(previous)) }.as_bool();
    let current_root = root(unsafe { GetForegroundWindow() });
    let plan = plan(previous_root, alive, target_root, current_root);
    let restored = plan == RestorePlan::Restore
        && unsafe {
            crate::input::force_foreground_attached(previous) || {
                sleep(Duration::from_millis(12));
                crate::input::force_foreground_attached(previous)
            }
        };
    let outcome = ForegroundOutcome::from_plan(plan, restored);
    if let Err(error) = sent {
        // The wheel may not have been inserted, so do not say it was sent.
        if outcome.foreground_restored() {
            return Err(error);
        }
        bail!("{error} Focus was not restored: the target window stays in front.");
    }
    Ok(outcome)
}

/// Return the current foreground window for desktop-scope keyboard and drag
/// operations, which intentionally target whatever the user can currently see.
pub fn foreground_window() -> Result<u64> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        bail!("no foreground window is available");
    }
    Ok(hwnd.0 as u64)
}

/// Return the root window that owns the screen point `(x, y)`.
///
/// A desktop-scope drag is coordinate-routed: the pointer press is delivered
/// to whatever window sits under the start point, not to the foreground
/// window. Resolving the target from the point keeps the drag and the
/// window it actually moves in agreement. This matters for
/// `WS_EX_NOACTIVATE` overlays (floating balls, HUDs) — they can never become
/// the foreground window, so a foreground-based target would always be a
/// different window and the drag would move the wrong thing.
pub fn window_root_at_point(x: i32, y: i32) -> Result<u64> {
    unsafe {
        let target = WindowFromPoint(POINT { x, y });
        if target.0.is_null() {
            bail!("no window under screen point ({x},{y})");
        }
        let root = GetAncestor(target, GA_ROOT);
        let hwnd = if root.0.is_null() { target } else { root };
        Ok(hwnd.0 as u64)
    }
}

/// The user's TrackMouseEvent hover interval. Fall back to the Windows
/// default if the desktop setting is unavailable.
pub fn hover_dwell() -> Duration {
    use windows::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETMOUSEHOVERTIME};
    let mut ms = 0u32;
    // SAFETY: SPI_GETMOUSEHOVERTIME writes one UINT to the supplied address.
    let result = unsafe {
        SystemParametersInfoW(
            SPI_GETMOUSEHOVERTIME,
            0,
            Some(std::ptr::from_mut(&mut ms).cast()),
            Default::default(),
        )
    };
    Duration::from_millis(if result.is_ok() { u64::from(ms) } else { 400 })
}

/// Move the real OS pointer to a desktop coordinate.
pub fn move_cursor_desktop(x: i32, y: i32) -> Result<()> {
    unsafe { SetCursorPos(x, y) }
        .map_err(|error| anyhow::anyhow!("SetCursorPos({x}, {y}) failed: {error}"))
}

/// Classify a `WM_NCHITTEST` result into the non-client regions where a
/// posted-message drag can NEVER work: the OS handles caption and border
/// drags with its interactive move/resize modal loop
/// (`WM_NCLBUTTONDOWN` → `DefWindowProc` → `WM_SYSCOMMAND SC_MOVE/SC_SIZE`),
/// which only real pointer input off the system input queue can drive.
/// Posted `WM_MOUSEMOVE` streams are simply discarded, so background
/// delivery must refuse with `background_unavailable` instead of reporting
/// a success that moved nothing.
pub fn classify_nc_move_resize_hit(hit: isize) -> Option<&'static str> {
    // Constant values per winuser.h; kept as literals because the windows
    // crate exposes hit-test codes as u32 while SendMessage returns LRESULT.
    match hit {
        2 => Some("caption / title bar"), // HTCAPTION
        4 => Some("size box"),            // HTGROWBOX / HTSIZE
        10..=17 => Some("resize border"), // HTLEFT..HTBOTTOMRIGHT
        _ => None,
    }
}

/// Screen-coordinate `WM_NCHITTEST` against the drag target's top-level
/// window. Returns the human-readable region name when the point falls on a
/// caption / resize border (the regions a posted drag cannot actuate), else
/// `None`. Uses `SendMessageTimeoutW(SMTO_ABORTIFHUNG)` so a hung target
/// cannot wedge the daemon; timeouts fail open (`None`) — the posted drag
/// then proceeds exactly as before this check existed.
pub fn non_client_move_resize_hit(root: u64, sx: i32, sy: i32) -> Option<&'static str> {
    use windows::Win32::UI::WindowsAndMessaging::{
        SendMessageTimeoutW, SMTO_ABORTIFHUNG, WM_NCHITTEST,
    };
    if root == 0 {
        return None;
    }
    let hwnd = HWND(root as *mut _);
    // Hit-test the top-level frame: the caption belongs to the root window
    // even when the caller resolved a child HWND as the drag target.
    let top = unsafe { GetAncestor(hwnd, GA_ROOT) };
    let top = if top.0.is_null() { hwnd } else { top };
    // WM_NCHITTEST takes SCREEN coordinates packed in LPARAM (signed 16-bit
    // each — correct for any virtual-desktop position within ±32767).
    let lp = LPARAM((((sy as i16 as u16 as u32) << 16) | (sx as i16 as u16 as u32)) as isize);
    let mut result: usize = 0;
    let ok = unsafe {
        SendMessageTimeoutW(
            top,
            WM_NCHITTEST,
            WPARAM(0),
            lp,
            SMTO_ABORTIFHUNG,
            200, // ms — a live window answers this in microseconds
            Some(&mut result),
        )
    };
    if ok.0 == 0 {
        return None; // timed out / hung target: fail open, post as before
    }
    classify_nc_move_resize_hit(result as isize)
}

#[cfg(test)]
mod drag_path_tests {
    use super::drag_path;

    #[test]
    fn long_steps_need_no_lead_point() {
        assert_eq!(
            drag_path((0, 0), (100, 0), 4, (4, 4)),
            vec![(25, 0), (50, 0), (75, 0), (100, 0)]
        );
    }

    #[test]
    fn short_first_step_gets_a_lead_point_past_the_drag_rectangle() {
        let path = drag_path((-200, 10), (-100, 60), 50, (4, 4));
        assert_eq!(path.len(), 49);
        assert_eq!(path[0], (-195, 13));
        assert_eq!(path[1], (-194, 13));
        assert_eq!(*path.last().unwrap(), (-100, 60));
        assert!((path[0].0 + 200).abs() > 4 || (path[0].1 - 10).abs() > 4);
        for pair in path.windows(2) {
            assert!(
                pair[1].0 >= pair[0].0 && pair[1].1 >= pair[0].1 && pair[1] != pair[0],
                "path jogged backward or repeated a point: {pair:?}"
            );
        }
    }

    #[test]
    fn lead_point_coinciding_with_step_emits_no_duplicate() {
        // Exact fraction match: lead = 5/100 = 0.05 == 2/40.
        let exact = drag_path((0, 0), (100, 0), 40, (4, 4));
        assert_eq!(exact[0], (5, 0));
        assert_eq!(exact[1], (8, 0));
        assert_eq!(*exact.last().unwrap(), (100, 0));
        assert!(exact.windows(2).all(|pair| pair[0] != pair[1]));

        // Rounding match strictly after lead: lead = 5/10 = 0.5; i = 26 (0.52)
        // and i = 27 (0.54) also round to (5, 0).
        let rounded = drag_path((0, 0), (10, 0), 50, (4, 4));
        assert_eq!(
            rounded,
            vec![(5, 0), (6, 0), (7, 0), (8, 0), (9, 0), (10, 0)]
        );
    }

    #[test]
    fn extreme_coordinates_and_threshold_do_not_overflow() {
        let path = drag_path((i32::MIN, 0), (i32::MAX, 0), 4, (i32::MAX, i32::MAX));
        assert_eq!(path[0], (0, 0));
        assert_eq!(*path.last().unwrap(), (i32::MAX, 0));
        assert!(path.windows(2).all(|pair| pair[1].0 > pair[0].0));
    }

    #[test]
    fn drags_inside_the_rectangle_get_no_lead_point() {
        assert_eq!(
            drag_path((5, 5), (8, 5), 3, (4, 4)),
            vec![(6, 5), (7, 5), (8, 5)]
        );
        assert_eq!(drag_path((5, 5), (5, 5), 2, (4, 4)), vec![(5, 5), (5, 5)]);
    }

    #[test]
    fn zero_steps_still_reach_the_end() {
        assert_eq!(drag_path((0, 0), (0, -30), 0, (4, 4)), vec![(0, -30)]);
    }
}

#[cfg(test)]
mod click_placement_tests {
    use super::{verify_window_click_position, POINT};

    #[test]
    fn window_click_accepts_the_exact_point_on_a_secondary_display() {
        let actual = POINT { x: -240, y: 80 };
        assert!(verify_window_click_position(-240, 80, Some(actual)).is_ok());
    }

    #[test]
    fn window_click_refuses_missing_or_clamped_positions_before_dispatch() {
        for actual in [
            None,
            Some(POINT { x: -239, y: 80 }),
            Some(POINT { x: -240, y: 79 }),
        ] {
            let error = verify_window_click_position(-240, 80, actual).unwrap_err();
            assert!(error.to_string().starts_with("foreground_unavailable:"));
        }
    }
}

#[cfg(test)]
mod cursor_restore_tests {
    use super::cursor_still_at_injected_click;

    #[test]
    fn restore_only_while_the_cursor_remains_at_the_injected_point() {
        assert!(cursor_still_at_injected_click(-100, 200, -100, 200));
        assert!(cursor_still_at_injected_click(-98, 198, -100, 200));
        assert!(!cursor_still_at_injected_click(-97, 200, -100, 200));
        assert!(!cursor_still_at_injected_click(-100, 203, -100, 200));
        assert!(!cursor_still_at_injected_click(i32::MIN, 0, i32::MAX, 0));
    }
}

#[cfg(test)]
mod cursor_clip_tests {
    use super::cursor_clip_excludes_point;
    use windows::Win32::Foundation::RECT;

    #[test]
    fn refuses_points_outside_a_valid_clip_and_allows_inclusive_top_left() {
        let clip = RECT {
            left: -100,
            top: 20,
            right: 50,
            bottom: 120,
        };
        assert!(!cursor_clip_excludes_point(Some(clip), -100, 20));
        assert!(!cursor_clip_excludes_point(Some(clip), 49, 119));
        assert!(cursor_clip_excludes_point(Some(clip), -101, 20));
        assert!(cursor_clip_excludes_point(Some(clip), 50, 20));
        assert!(cursor_clip_excludes_point(Some(clip), 0, 120));
    }

    #[test]
    fn invalid_or_unavailable_clip_preserves_the_existing_path() {
        let invalid = RECT {
            left: 10,
            top: 20,
            right: 10,
            bottom: 30,
        };
        assert!(!cursor_clip_excludes_point(Some(invalid), 1, 2));
        assert!(!cursor_clip_excludes_point(None, 1, 2));
    }
}

#[cfg(test)]
mod wheel_tests {
    use super::{post_click_on, posted_press_message, wheel_mouse_data};
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};
    use windows::core::{w, HSTRING, PCWSTR};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::Graphics::Gdi::ScreenToClient;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Controls::WM_MOUSELEAVE;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
        GetWindowLongPtrW, PeekMessageW, RegisterClassW, SetWindowLongPtrW, UnregisterClassW,
        CS_DBLCLKS, GWLP_USERDATA, MSG, PM_REMOVE, WINDOW_EX_STYLE, WM_LBUTTONDBLCLK,
        WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WNDCLASSW, WS_POPUP,
    };

    const TRACE_CAPACITY: usize = 1024;
    const PUMP_TIMEOUT: Duration = Duration::from_secs(10);
    // The receiver is a hidden 100x100 window far off every monitor, so the
    // real cursor is never over it. Its button is the centre square.
    const ORIGIN: i32 = -32000;
    const SIZE: i32 = 100;
    const BUTTON: std::ops::Range<i32> = 40..60;
    const ON_BUTTON: i32 = 50;

    /// Receiver state shaped after SDL 2's Win32 window procedure (#5071):
    /// the pointer position comes only from `WM_MOUSEMOVE` and
    /// `WM_MOUSELEAVE`, and a click completes on a release over the button
    /// that a press over the button started. Atomics only, so the window
    /// procedure neither allocates nor locks while its thread is suspended.
    struct MouseTrace {
        len: AtomicUsize,
        messages: [AtomicU32; TRACE_CAPACITY],
        x: AtomicI32,
        y: AtomicI32,
        tracked: AtomicBool,
        pressed: AtomicBool,
        clicks: AtomicUsize,
    }

    impl MouseTrace {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                len: AtomicUsize::new(0),
                messages: std::array::from_fn(|_| AtomicU32::new(0)),
                x: AtomicI32::new(-1),
                y: AtomicI32::new(-1),
                tracked: AtomicBool::new(false),
                pressed: AtomicBool::new(false),
                clicks: AtomicUsize::new(0),
            })
        }

        fn on_button(&self) -> bool {
            BUTTON.contains(&self.x.load(Ordering::Acquire))
                && BUTTON.contains(&self.y.load(Ordering::Acquire))
        }

        fn move_to(&self, x: i32, y: i32) {
            self.x.store(x, Ordering::Release);
            self.y.store(y, Ordering::Release);
            if !self.on_button() {
                self.pressed.store(false, Ordering::Release);
            }
        }

        fn press(&self) {
            self.pressed.store(self.on_button(), Ordering::Release);
        }

        fn release(&self) {
            if self.pressed.swap(false, Ordering::AcqRel) && self.on_button() {
                self.clicks.fetch_add(1, Ordering::AcqRel);
            }
        }

        fn record(&self, msg: u32) {
            let index = self.len.fetch_add(1, Ordering::AcqRel);
            if let Some(slot) = self.messages.get(index) {
                slot.store(msg, Ordering::Release);
            }
        }

        fn snapshot(&self) -> Vec<u32> {
            let len = self.len.load(Ordering::Acquire);
            assert!(
                len <= TRACE_CAPACITY,
                "trace overflowed with {len} messages"
            );
            self.messages[..len]
                .iter()
                .map(|msg| msg.load(Ordering::Acquire))
                .collect()
        }
    }

    /// Like SDL, the first move while untracked asks Windows for a leave.
    /// The cursor is not over the window, so Windows posts `WM_MOUSELEAVE`
    /// at once. The leave moves the pointer to the real cursor clamped to the
    /// window, which is off the button and cancels a pending press.
    unsafe extern "system" fn sdl_like_window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let trace = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const MouseTrace;
        let Some(trace) = trace.as_ref() else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };
        match msg {
            WM_MOUSEMOVE => {
                if !trace.tracked.load(Ordering::Acquire) {
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let tracked = TrackMouseEvent(&mut track).is_ok();
                    trace.tracked.store(tracked, Ordering::Release);
                }
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                trace.move_to(x, y);
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => trace.press(),
            WM_LBUTTONUP => trace.release(),
            WM_MOUSELEAVE => {
                let mut cursor = POINT::default();
                let _ = GetCursorPos(&mut cursor);
                let _ = ScreenToClient(hwnd, &mut cursor);
                trace.move_to(cursor.x.clamp(0, SIZE - 1), cursor.y.clamp(0, SIZE - 1));
                trace.tracked.store(false, Ordering::Release);
            }
            _ => return DefWindowProcW(hwnd, msg, wparam, lparam),
        }
        trace.record(msg);
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    struct PumpedWindow {
        hwnd: HWND,
        trace: Arc<MouseTrace>,
        stop: Arc<AtomicBool>,
        stopped: mpsc::Receiver<()>,
        pump: Option<JoinHandle<()>>,
    }

    impl PumpedWindow {
        fn spawn(class_name: &'static str) -> Self {
            let trace = MouseTrace::new();
            let pump_trace = Arc::clone(&trace);
            let stop = Arc::new(AtomicBool::new(false));
            let pump_stop = Arc::clone(&stop);
            let (hwnd_tx, hwnd_rx) = mpsc::channel();
            let (stopped_tx, stopped) = mpsc::channel();
            let pump = std::thread::spawn(move || unsafe {
                let instance = GetModuleHandleW(None).expect("module handle");
                let class_name = HSTRING::from(class_name);
                let class = WNDCLASSW {
                    style: CS_DBLCLKS,
                    lpfnWndProc: Some(sdl_like_window_proc),
                    hInstance: instance.into(),
                    lpszClassName: PCWSTR(class_name.as_ptr()),
                    ..Default::default()
                };
                assert_ne!(RegisterClassW(&class), 0, "register window class");
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class.lpszClassName,
                    w!(""),
                    WS_POPUP,
                    ORIGIN,
                    ORIGIN,
                    SIZE,
                    SIZE,
                    None,
                    None,
                    Some(instance.into()),
                    None,
                )
                .expect("create SDL-like window");
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, Arc::as_ptr(&pump_trace) as isize);
                hwnd_tx.send(hwnd.0 as isize).expect("send window handle");
                let mut msg = MSG::default();
                while !pump_stop.load(Ordering::Acquire) {
                    if PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        DispatchMessageW(&msg);
                    } else {
                        std::thread::yield_now();
                    }
                }
                let _ = DestroyWindow(hwnd);
                let _ = UnregisterClassW(class.lpszClassName, Some(instance.into()));
                drop(pump_trace);
                let _ = stopped_tx.send(());
            });
            let hwnd = hwnd_rx.recv_timeout(PUMP_TIMEOUT).expect("SDL-like window");
            Self {
                hwnd: HWND(hwnd as *mut _),
                trace,
                stop,
                stopped,
                pump: Some(pump),
            }
        }

        fn finish(mut self, expected: usize) -> (Vec<u32>, usize) {
            let deadline = Instant::now() + PUMP_TIMEOUT;
            while self.trace.len.load(Ordering::Acquire) < expected {
                assert!(
                    Instant::now() < deadline,
                    "pump recorded {expected} messages in time"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            self.stop.store(true, Ordering::Release);
            self.stopped
                .recv_timeout(PUMP_TIMEOUT)
                .expect("pump thread stopped in time");
            let pump = self.pump.take().expect("pump thread");
            pump.join().expect("pump thread panicked");
            (
                self.trace.snapshot(),
                self.trace.clicks.load(Ordering::Acquire),
            )
        }
    }

    impl Drop for PumpedWindow {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if self.stopped.recv_timeout(PUMP_TIMEOUT).is_ok() {
                if let Some(pump) = self.pump.take() {
                    let _ = pump.join();
                }
            }
        }
    }

    #[test]
    fn hit_test_tracks_native_siblings_covering_a_cached_control() {
        use windows::Win32::UI::WindowsAndMessaging::{WS_CHILD, WS_VISIBLE};

        // An isolated, hidden parent keeps both children off the desktop.
        // Only their relative Z order changes. No cursor or input involved.
        unsafe {
            let root = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                ORIGIN,
                ORIGIN,
                SIZE,
                SIZE,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let child = |parent| {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("BUTTON"),
                    w!(""),
                    WS_CHILD | WS_VISIBLE,
                    0,
                    0,
                    SIZE,
                    SIZE,
                    Some(parent),
                    None,
                    None,
                    None,
                )
                .unwrap()
            };
            let target = child(root);
            let hits = || {
                super::hits_control(
                    root.0 as u64,
                    target.0 as u64,
                    ORIGIN + ON_BUTTON,
                    ORIGIN + ON_BUTTON,
                )
            };
            assert!(hits());
            child(target);
            assert!(hits(), "a nested native control is part of the target");
            let sibling = child(root);
            windows::Win32::UI::WindowsAndMessaging::SetWindowPos(
                sibling,
                Some(windows::Win32::UI::WindowsAndMessaging::HWND_TOP),
                0,
                0,
                SIZE,
                SIZE,
                windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE,
            )
            .unwrap();
            assert!(!hits(), "a covering sibling is not the admitted target");
            DestroyWindow(root).unwrap();
        }
    }

    /// `post_click_on` acquires the process-wide `DesktopState` focus loan;
    /// serialize direct unit-test callers like production's `DesktopCall`.
    static POST_CLICK_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn posted_click_is_delivered_when_calling_thread_cannot_be_paused() {
        let _serial = POST_CLICK_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        unsafe {
            let instance = GetModuleHandleW(None).expect("module handle");
            let class = WNDCLASSW {
                lpfnWndProc: Some(sdl_like_window_proc),
                hInstance: instance.into(),
                lpszClassName: w!("CuaPostedClickCallingThread"),
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&class), 0);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class.lpszClassName,
                w!(""),
                WS_POPUP,
                ORIGIN,
                ORIGIN,
                SIZE,
                SIZE,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .expect("create window");
            let trace = MouseTrace::new();
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, Arc::as_ptr(&trace) as isize);
            assert!(super::SuspendedThread::suspend(hwnd).unwrap().is_none());
            post_click_on(hwnd, ON_BUTTON, ON_BUTTON, 1, "left").expect("post without pause");
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, Some(hwnd), 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
            assert_eq!(
                trace.snapshot(),
                [WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSELEAVE]
            );
            assert_eq!(trace.clicks.load(Ordering::Acquire), 1);
            DestroyWindow(hwnd).expect("destroy window");
            UnregisterClassW(class.lpszClassName, Some(instance.into())).expect("unregister class");
        }
    }

    #[test]
    fn posted_click_completes_before_the_leave_its_move_triggers() {
        let _serial = POST_CLICK_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let window = PumpedWindow::spawn("CuaPostedClickSdlLeave");
        for _ in 0..200 {
            post_click_on(window.hwnd, ON_BUTTON, ON_BUTTON, 1, "left").expect("post click");
        }
        let (trace, clicks) = window.finish(200 * 4);

        for (click, messages) in trace.chunks(4).enumerate() {
            assert_eq!(
                messages,
                [WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSELEAVE],
                "click {click}"
            );
        }
        assert_eq!(trace.len(), 200 * 4);
        assert_eq!(clicks, 200);
    }

    #[test]
    fn posted_double_click_queues_move_press_release_per_click() {
        let _serial = POST_CLICK_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let window = PumpedWindow::spawn("CuaPostedClickSdlDouble");
        post_click_on(window.hwnd, ON_BUTTON, ON_BUTTON, 2, "left").expect("post double click");
        let (trace, clicks) = window.finish(2 * 4);
        let messages: Vec<u32> = trace
            .into_iter()
            .filter(|&msg| msg != WM_MOUSELEAVE)
            .collect();

        assert_eq!(
            messages,
            [
                WM_MOUSEMOVE,
                WM_LBUTTONDOWN,
                WM_LBUTTONUP,
                WM_MOUSEMOVE,
                WM_LBUTTONDBLCLK,
                WM_LBUTTONUP
            ]
        );
        assert_eq!(clicks, 2);
    }

    #[test]
    fn posted_double_click_uses_the_win32_double_click_message() {
        assert_eq!(
            posted_press_message(WM_LBUTTONDOWN, WM_LBUTTONDBLCLK, 0, true),
            WM_LBUTTONDOWN
        );
        assert_eq!(
            posted_press_message(WM_LBUTTONDOWN, WM_LBUTTONDBLCLK, 1, true),
            WM_LBUTTONDBLCLK
        );
        assert_eq!(
            posted_press_message(WM_LBUTTONDOWN, WM_LBUTTONDBLCLK, 2, true),
            WM_LBUTTONDOWN
        );
        assert_eq!(
            posted_press_message(WM_LBUTTONDOWN, WM_LBUTTONDBLCLK, 1, false),
            WM_LBUTTONDOWN
        );
    }

    #[test]
    fn wheel_data_is_signed_wheel_delta_per_tick_bit_cast_to_u32() {
        // +ticks scroll up / right; -ticks down / left. The signed notch count
        // is carried as a two's-complement u32 in `mouseData`.
        for (ticks, expected) in [
            (0, 0u32),
            (1, 120),
            (3, 360),
            (-1, 0xFFFF_FF88),
            (-3, 0xFFFF_FE98),
        ] {
            assert_eq!(wheel_mouse_data(ticks), expected, "ticks={ticks}");
        }
    }
}

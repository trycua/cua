// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background mouse injection via PostMessage.
//!
//! All clicks target the **deepest child** HWND at the click point
//! (via ChildWindowFromPointEx), so the message never reaches the top-level
//! chrome that would call SetForegroundWindow in response to WM_LBUTTONDOWN.

use super::inject::{target_visible_at_point, NoActivateGuard};
use super::refuse_uipi;
use crate::focus::{self, foreground_refused, window_label, Fronted};
use anyhow::{anyhow, bail, Result};
use cua_driver_core::desktop_state::{desktop, DesktopMode, Dispatch, Worker};
use cua_driver_core::drag_path::{DragPath, CUT_SETTLE};
use cua_driver_core::os::{Click, Drag, Effect, Refusal, RefusalCode};
use cua_driver_core::pacing;
use std::thread::sleep;
use std::time::{Duration, Instant};
use windows::core::{Error, Owned};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Diagnostics::Debug::{self, GetThreadContext, CONTEXT};
use windows::Win32::System::Threading;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEINPUT, MOUSE_EVENT_FLAGS, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ChildWindowFromPointEx, GetAncestor, GetClassLongPtrW, GetClipCursor, GetCursorPos,
    GetForegroundWindow, GetGUIThreadInfo, GetSystemMetrics, GetWindowLongPtrW, IsWindow,
    PostMessageW, SetCursorPos, SetWindowPos, WindowFromPoint, CS_DBLCLKS, CWP_SKIPDISABLED,
    CWP_SKIPINVISIBLE, CWP_SKIPTRANSPARENT, GA_ROOT, GCL_STYLE, GUITHREADINFO, GWL_EXSTYLE,
    HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, SET_WINDOW_POS_FLAGS, SM_CXDRAG, SM_CXVIRTUALSCREEN,
    SM_CYDRAG, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDBLCLK, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE, WM_RBUTTONDBLCLK, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WS_EX_TOPMOST,
};

const MK_LBUTTON: u32 = 0x0001;
const MK_MBUTTON: u32 = 0x0010;
const MK_RBUTTON: u32 = 0x0002;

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

/// Post a click at **screen** coordinates, resolving the deepest child of
/// `root_hwnd` at that point.  Call this when you already have screen coords.
pub fn post_click_screen(root: u64, sx: i32, sy: i32, count: usize, button: &str) -> Result<()> {
    let root_hwnd = HWND(root as *mut _);
    let screen_pt = POINT { x: sx, y: sy };
    let (target, client) = deepest_child(root_hwnd, screen_pt);
    post_click_on(target, client.x, client.y, count, button)
}

// Skipping a disabled child could silently scroll or press its parent.
// Check the full chain, including the root.
pub(crate) fn pointer_receiver(root: u64, pid: u32, x: i32, y: i32) -> Result<u64> {
    use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetClientRect, IsChild, IsIconic, IsWindowVisible, GA_ROOT,
    };
    let mut window = HWND(root as *mut _);
    if unsafe { GetAncestor(window, GA_ROOT) } != window {
        bail!("the window is not a top-level one");
    }
    for _ in 0..16 {
        let mut point = POINT { x, y };
        let mut rect = RECT::default();
        unsafe {
            if crate::win32::window_owner_pid(window.0 as u64) != Some(pid)
                || !IsWindowEnabled(window).as_bool()
                || !IsWindowVisible(window).as_bool()
                || IsIconic(window).as_bool()
                || !ScreenToClient(window, &mut point).as_bool()
                || GetClientRect(window, &mut rect).is_err()
                || !(rect.left..rect.right).contains(&point.x)
                || !(rect.top..rect.bottom).contains(&point.y)
            {
                bail!("nothing at the point takes pointer input");
            }
            let child =
                ChildWindowFromPointEx(window, point, CWP_SKIPINVISIBLE | CWP_SKIPTRANSPARENT);
            if child == window {
                return Ok(window.0 as u64);
            }
            if child.is_invalid() || !IsChild(window, child).as_bool() {
                bail!("the control at the point changed");
            }
            window = child;
        }
    }
    bail!("the control at the point could not be found")
}

fn wheel_params(x: i32, y: i32, ticks: i32) -> Result<(WPARAM, LPARAM)> {
    // WM_MOUSEWHEEL packs a signed delta in the high word and uses screen
    // coordinates, unlike the client coordinates used by button messages.
    let delta = i16::try_from(
        ticks
            .checked_mul(WHEEL_DELTA)
            .ok_or_else(|| anyhow!("wheel delta overflow"))?,
    )?;
    let screen = crate::lparam::pack_xy(x, y).map_err(|e| anyhow!("{e}"))?;
    Ok((
        WPARAM((delta as u16 as usize) << 16),
        LPARAM(screen as isize),
    ))
}

pub(crate) fn post_wheel(
    root: u64,
    pid: u32,
    receiver: u64,
    screen: (i32, i32),
    ticks: i32,
    horizontal: bool,
) -> Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::{WM_MOUSEHWHEEL, WM_MOUSEWHEEL};
    let (x, y) = screen;
    let (wparam, lparam) = wheel_params(x, y, ticks)?;
    refuse_uipi(receiver)?;
    if pointer_receiver(root, pid, x, y)? != receiver {
        bail!("the control at the point changed");
    }
    let message = if horizontal {
        WM_MOUSEHWHEEL
    } else {
        WM_MOUSEWHEEL
    };
    Dispatch::current().admit()?;
    unsafe {
        PostMessageW(Some(HWND(receiver as *mut _)), message, wparam, lparam)?;
    }
    Ok(())
}

#[test]
fn posted_wheel_preserves_signed_screen_coordinates_and_delta() {
    for ticks in [-150, -1, 1, 150] {
        let (wp, lp) = wheel_params(-1800, 450, ticks).unwrap();
        assert_eq!((wp.0 >> 16) as i16 as i32, ticks * 120);
        assert_eq!(wp.0 & 0xffff, 0);
        assert_eq!(crate::lparam::unpack_x(lp.0 as u32), -1800);
        assert_eq!(crate::lparam::unpack_y(lp.0 as u32), 450);
    }
    assert!(wheel_params(32768, 0, 1).is_err());
    assert!(wheel_params(0, 0, 274).is_err());
}

pub(crate) fn post_button(button: &cua_driver_core::os::Button, down: bool) -> Result<()> {
    let hwnd = HWND(button.receiver as *mut _);
    let root = HWND(button.target.window.0 as *mut _);
    if root_of(hwnd) != root
        || crate::win32::window_owner_pid(button.receiver) != Some(button.target.pid.0)
    {
        bail!("The pointer target changed owners")
    }
    let (x, y) = whole(button.screen);
    let mut pt = POINT { x, y };
    if !unsafe { ScreenToClient(hwnd, &mut pt) }.as_bool() {
        bail!("The pointer target disappeared")
    }
    let at = make_lparam(pt.x, pt.y);
    let (press, _, release, flag) = button_messages(&button.name);
    if down {
        refuse_uipi(button.receiver)?;
        let _worker = focus::behind(root)?;
        let _guard = NoActivateGuard::arm(hwnd);
        Dispatch::current().admit()?;
        unsafe { PostMessageW(Some(hwnd), press, WPARAM(flag as usize), at)? }
    } else {
        unsafe { PostMessageW(Some(hwnd), release, WPARAM(0), at)? }
    }
    Ok(())
}

fn button_messages(button: &str) -> (u32, u32, u32, u32) {
    match button {
        "right" => (WM_RBUTTONDOWN, WM_RBUTTONDBLCLK, WM_RBUTTONUP, MK_RBUTTON),
        "middle" => (WM_MBUTTONDOWN, WM_MBUTTONDBLCLK, WM_MBUTTONUP, MK_MBUTTON),
        _ => (WM_LBUTTONDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONUP, MK_LBUTTON),
    }
}

#[test]
fn a_held_button_releases_the_same_button_as_a_complete_click() {
    for (name, down, up, held) in [
        ("left", WM_LBUTTONDOWN, WM_LBUTTONUP, MK_LBUTTON),
        ("middle", WM_MBUTTONDOWN, WM_MBUTTONUP, MK_MBUTTON),
        ("right", WM_RBUTTONDOWN, WM_RBUTTONUP, MK_RBUTTON),
    ] {
        let (press, _, release, flag) = button_messages(name);
        assert_eq!((press, release, flag), (down, up, held));
    }
}

/// Internal: post click messages to `hwnd` using its own client coordinates.
fn post_click_on(hwnd: HWND, x: i32, y: i32, count: usize, button: &str) -> Result<()> {
    refuse_uipi(hwnd.0 as u64)?;

    let (down_msg, double_msg, up_msg, mk_flag) = button_messages(button);
    let lparam = make_lparam(x, y);
    let wdown = WPARAM(mk_flag as usize);
    let wup = WPARAM(0);
    let wants_double = unsafe { (GetClassLongPtrW(hwnd, GCL_STYLE) as u32 & CS_DBLCLKS.0) != 0 };
    let target_root = root_of(hwnd);

    // Posted pointer messages are normally non-activating, but WebView hosts can
    // call SetForegroundWindow from their event handlers. Keep the top-level
    // categorically non-activatable until the complete burst has settled.
    let (_worker, prev_fg) = focus::behind(target_root)?;
    let _noact = NoActivateGuard::arm(hwnd);
    let unavailable = |error: Error| anyhow!("target thread: {error}");
    for i in 0..count {
        let press_msg = posted_press_message(down_msg, double_msg, i, wants_double);
        let live = || unsafe {
            (
                IsWindow(Some(hwnd)).as_bool(),
                GetForegroundWindow().0 as u64,
            )
        };
        let (target, prior) = (target_root.0 as u64, prev_fg.0 as u64);
        Dispatch::current().admit_press(i, target, prior, live)?;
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
            sleep(pacing::multi_click_gap());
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

/// Press-drag-release via PostMessage, resolving the **deepest child** at the
/// drag-start screen point and posting in that child's client coordinates.
///
/// A child-windowed control (a WinForms `Panel`, a Win32 child canvas, …)
/// never sees a drag posted to its top-level frame, which ignores messages over
/// a region it doesn't own. This mirrors `post_click`: it hit-tests down to the deepest descendant
/// under the start point and targets that HWND for the whole gesture (a drag
/// stays within one control), with each point converted to the child's own
/// client space. Endpoints are given in **screen** coordinates.
pub(crate) fn post_drag(root: u64, path: &DragPath, drag: &Drag) -> Result<()> {
    let root = HWND(root as *mut _);
    let from = whole(path.start());
    let (target, from) = deepest_child(
        root,
        POINT {
            x: from.0,
            y: from.1,
        },
    );
    refuse_uipi(target.0 as u64)?;
    let _worker = focus::behind(root)?;
    let thread = unsafe { super::GetWindowThreadProcessId(target, None) };
    let (down, _, up, flag) = button_messages(&drag.button);
    let dispatch = Dispatch::current();
    let post = |msg, flags, pos| unsafe { PostMessageW(Some(target), msg, WPARAM(flags), pos) };
    if ole_drag_capture(thread).is_some() {
        // Even a buttonless move would end that loop with a drop, and so would
        // foreground input: no route is offered until the session ends.
        let why = "the window's UI thread is already in a drag-and-drop session";
        let refusal = Refusal::new(RefusalCode::BackgroundUnavailable, why);
        return Err(refusal.reason(DRAG_SESSION).into());
    }
    let mut last = make_lparam(from.x, from.y);
    dispatch.admit()?;
    post(WM_MOUSEMOVE, 0, last)?;
    post(down, flag as usize, last)?;
    let path = path.map_points(|point| {
        let (x, y) = whole(point);
        let mut client = POINT { x, y };
        unsafe {
            let _ = ScreenToClient(target, &mut client);
        }
        (f64::from(client.x), f64::from(client.y))
    });
    let pause = path.pause(Duration::from_millis(drag.duration_ms));
    let mut session = None;
    let result = (|| -> Result<()> {
        sleep(pacing::click_gap());
        for (x, y) in path.points() {
            session = ole_drag_capture(thread);
            if session.is_some() {
                return Ok(());
            }
            let (x, y) = whole((x, y));
            let point = make_lparam(x, y);
            dispatch.admit()?;
            post(WM_MOUSEMOVE, flag as usize, point)?;
            last = point;
            sleep(pause);
        }
        Ok(())
    })();
    if session.is_none() {
        // A source that starts the drag on the last move sent must be seen
        // before its loop pumps the release. A UI thread busy for longer than
        // this still takes the release into a drag that was never seen.
        sleep(pacing::click_gap().saturating_sub(pause));
        session = ole_drag_capture(thread);
    }
    if let Some(capture) = session {
        return Err(cancel_ole_drag(thread, capture, || post(up, 0, last)).into());
    }
    post(up, 0, last)?;
    result
}

/// The capture window ole32 `DoDragDrop` holds on `thread` while its loop
/// runs. The thread's OLE clipboard window shares the class but never holds
/// capture.
fn ole_drag_capture(thread: u32) -> Option<HWND> {
    if thread == 0 {
        // GetGUIThreadInfo(0) reads the foreground thread.
        return None;
    }
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetGUIThreadInfo(thread, &mut info) }.ok()?;
    let capture = info.hwndCapture;
    (!capture.is_invalid()
        && super::delivery::read_class_name(capture.0 as u64) == "CLIPBRDWNDCLASS")
        .then_some(capture)
}

/// The refusal reason macOS gives for the same case.
const DRAG_SESSION: &str = "drag_and_drop_session";

/// `DoDragDrop` finds the drop target under the real cursor and ends on the
/// next release it pumps, so posted moves never reach the target and a posted
/// release drops the data on whatever is under the user's pointer. Escape
/// ends the loop without a drop; the release then finishes the press the way
/// a user's Escape-then-release does. Only the end of the loop is observable,
/// not how it ended, so the effect stays uncertain.
fn cancel_ole_drag(
    thread: u32,
    capture: HWND,
    release: impl FnOnce() -> windows::core::Result<()>,
) -> Refusal {
    let escape = WPARAM(VK_ESCAPE.0 as usize);
    let _ = unsafe { PostMessageW(Some(capture), WM_KEYDOWN, escape, LPARAM(1)) };
    let ended = desktop().poll(
        Instant::now() + Duration::from_millis(500),
        Duration::from_millis(10),
        || ole_drag_capture(thread).is_none().then_some(()),
    );
    if ended.is_none() {
        return Refusal::uncertain(
            "the drag started a drag-and-drop session that kept running after Escape; it \
             drops where the pointer is next released",
        )
        .reason(DRAG_SESSION);
    }
    let _ = release();
    Refusal::background(
        "the drag started a drag-and-drop session, which follows the real pointer, so \
         nothing was dropped at the end point; Escape was sent and the session ended",
    )
    .reason(DRAG_SESSION)
    .effect(Effect::Uncertain)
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
    let is_chromium = crate::hybrid_chromium::is_chromium_window_class(&class_name);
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
            if crate::hybrid_chromium::is_chromium_window_class(&class) {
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

pub(crate) fn root_of(hwnd: HWND) -> HWND {
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    if root.0.is_null() {
        hwnd
    } else {
        root
    }
}

fn root_at_point(x: i32, y: i32) -> HWND {
    let top = unsafe { WindowFromPoint(POINT { x, y }) };
    if top.0.is_null() {
        HWND::default()
    } else {
        root_of(top)
    }
}

const WINUI_POPUP_CLASS: &str = "Microsoft.UI.Content.PopupWindowSiteBridge";

#[cfg(test)]
fn is_winui_popup_class(class: &str) -> bool {
    class == WINUI_POPUP_CLASS
}

fn is_winui_popup_class_utf16(class: &[u16]) -> bool {
    class.len() == WINUI_POPUP_CLASS.len()
        && class.iter().copied().eq(WINUI_POPUP_CLASS.encode_utf16())
}

fn is_winui_popup_hwnd(hwnd: HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;

    if hwnd.0.is_null() {
        return false;
    }
    let mut buf = [0u16; 64];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    len > 0 && is_winui_popup_class_utf16(&buf[..len as usize])
}

fn whole((x, y): (f64, f64)) -> (i32, i32) {
    (x.round() as i32, y.round() as i32)
}

fn pointer_position() -> Option<(i32, i32)> {
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point) }.ok()?;
    Some((point.x, point.y))
}

/// The user's pointer, which goes back when this drops, unless it has moved
/// from where input left it.
struct BorrowedPointer {
    was: Option<(i32, i32)>,
    left: Option<(i32, i32)>,
}

impl BorrowedPointer {
    fn take() -> Self {
        Self {
            was: DesktopMode::prior(pointer_position),
            left: None,
        }
    }

    /// Input left the pointer here. Retained-mode apps can lose queued input
    /// if the pointer is warped away before they consume it, and nothing
    /// reports that they did: a sent WM_NULL overtakes queued mouse input.
    fn give_back(mut self, at: (i32, i32), settle: Duration) {
        if self.was.is_some() {
            sleep(settle);
        }
        self.left = Some(at);
    }
}

impl Drop for BorrowedPointer {
    fn drop(&mut self) {
        let Some(((x, y), left)) = self.was.zip(self.left) else {
            return;
        };
        if pointer_position().is_some_and(|now| still_at(now, left)) {
            let _ = unsafe { SetCursorPos(x, y) };
        }
    }
}

fn still_at((x, y): (i32, i32), left: (i32, i32)) -> bool {
    x.abs_diff(left.0) <= 2 && y.abs_diff(left.1) <= 2
}

/// The target above the other windows without its activation, for input that
/// goes to whatever is under the pointer. Dropping it restores the order.
struct Raised {
    target: HWND,
    previous: HWND,
    was_topmost: bool,
    _still: NoActivateGuard,
    _worker: Worker,
}

const ORDER_ONLY: SET_WINDOW_POS_FLAGS =
    SET_WINDOW_POS_FLAGS(SWP_NOACTIVATE.0 | SWP_NOMOVE.0 | SWP_NOSIZE.0);

impl Raised {
    fn new(target: u64) -> Result<Self> {
        refuse_uipi(target)?;
        let target = HWND(target as *mut _);
        let (worker, previous) = focus::behind(target)?;
        Dispatch::current().admit()?;
        let style = unsafe { GetWindowLongPtrW(target, GWL_EXSTYLE) } as u32;
        let raised = Self {
            target,
            previous,
            was_topmost: style & WS_EX_TOPMOST.0 != 0,
            _still: NoActivateGuard::arm(target),
            _worker: worker,
        };
        let _ = unsafe { SetWindowPos(target, Some(HWND_TOPMOST), 0, 0, 0, 0, ORDER_ONLY) };
        Ok(raised)
    }
}

impl Drop for Raised {
    fn drop(&mut self) {
        let place = |window, after| unsafe {
            let _ = SetWindowPos(window, Some(after), 0, 0, 0, 0, ORDER_ONLY);
        };
        if !self.was_topmost {
            place(self.target, HWND_NOTOPMOST);
        }
        if !self.previous.0.is_null() && self.previous != self.target {
            place(self.previous, HWND_TOP);
        }
    }
}

fn insert(events: &[INPUT]) -> bool {
    events.is_empty()
        || unsafe { SendInput(events, std::mem::size_of::<INPUT>() as i32) } as usize
            == events.len()
}

/// Modifier keys held through the system input queue, so that apps that poll
/// `GetKeyState` (WPF, Chromium) see them. Dropping them releases them.
struct HeldKeys(Vec<INPUT>);

impl HeldKeys {
    fn press(modifiers: &[String]) -> Result<Self> {
        let (downs, ups) = super::keyboard::modifier_hold_inputs(modifiers);
        let held = Self(ups);
        if !insert(&downs) {
            bail!("SendInput did not insert the modifier keys, so no mouse input was sent");
        }
        if !downs.is_empty() {
            sleep(Duration::from_millis(5));
        }
        Ok(held)
    }

    /// Releasing twice is safe, and a chord inserted in part must not leave a
    /// key held.
    fn release(mut self) -> Result<()> {
        let ups = std::mem::take(&mut self.0);
        if !insert(&ups) && !insert(&ups) {
            return Err(Refusal::uncertain("the modifier keys may still be held").into());
        }
        Ok(())
    }
}

impl Drop for HeldKeys {
    fn drop(&mut self) {
        if !insert(&self.0) {
            insert(&self.0);
        }
    }
}

fn mouse_input((dx, dy): (i32, i32), data: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// The event at a screen point, in coordinates that span the union of all
/// monitors: without VIRTUALDESK they are relative to the primary one only
/// (#1979).
fn at_point((x, y): (i32, i32), flags: MOUSE_EVENT_FLAGS) -> INPUT {
    let metric = |index| unsafe { GetSystemMetrics(index) };
    let at = crate::virtualdesk::to_virtualdesk_absolute(
        x,
        y,
        metric(SM_XVIRTUALSCREEN),
        metric(SM_YVIRTUALSCREEN),
        metric(SM_CXVIRTUALSCREEN).max(1),
        metric(SM_CYVIRTUALSCREEN).max(1),
    );
    mouse_input(
        at,
        0,
        flags | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
    )
}

const POINTER_MOVE_CONFIRM_TIMEOUT: Duration = Duration::from_millis(50);
const POINTER_MOVE_YIELD_WINDOW: Duration = Duration::from_millis(2);
const POINTER_MOVE_POLL_STEP: Duration = Duration::from_millis(1);

fn confirm_pointer_position<E>(
    target: (i32, i32),
    mut check_dispatch: impl FnMut() -> Result<(), E>,
    mut read_pos: impl FnMut() -> Option<(i32, i32)>,
    mut wait_step: impl FnMut() -> bool,
) -> Result<bool, E> {
    check_dispatch()?;
    if read_pos() == Some(target) {
        return Ok(true);
    }
    while wait_step() {
        check_dispatch()?;
        if read_pos() == Some(target) {
            return Ok(true);
        }
    }
    check_dispatch()?;
    Ok(read_pos() == Some(target))
}

fn nudge_point(
    (x, y): (i32, i32),
    virt_x: i32,
    virt_y: i32,
    virt_w: i32,
    virt_h: i32,
) -> Option<(i32, i32)> {
    if x > virt_x {
        Some((x - 1, y))
    } else if virt_w > 1 {
        Some((x + 1, y))
    } else if y > virt_y {
        Some((x, y - 1))
    } else if virt_h > 1 {
        Some((x, y + 1))
    } else {
        None
    }
}

fn confirm_popup_pointer_move<E>(
    target: (i32, i32),
    nudge: Option<(i32, i32)>,
    mut move_and_confirm: impl FnMut((i32, i32)) -> Result<bool, E>,
) -> Result<bool, E> {
    if let Some(point) = nudge {
        if !move_and_confirm(point)? {
            return Ok(false);
        }
    }
    move_and_confirm(target)
}

fn send_and_confirm_pointer_move(
    target: (i32, i32),
    start: Instant,
    deadline: Instant,
) -> Result<bool> {
    if !insert(&[at_point(target, MOUSEEVENTF_MOVE)]) {
        return Ok(false);
    }
    // GetCursorPos can lag SendInput. Yield first to avoid paying a full
    // Windows timer tick for a move that is already in the input queue.
    confirm_pointer_position(
        target,
        || Dispatch::current().check(),
        pointer_position,
        || {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            if now.saturating_duration_since(start) < POINTER_MOVE_YIELD_WINDOW {
                std::thread::yield_now();
            } else {
                sleep(POINTER_MOVE_POLL_STEP.min(deadline - now));
            }
            true
        },
    )
}

/// Reopened WinUI menus need motion in the pointer input stream (#11230).
/// SetCursorPos bypasses that stream, and Windows can drop zero-delta moves.
fn move_pointer_for_winui_popup(at: (i32, i32)) -> Result<bool> {
    Dispatch::current().admit()?;
    let nudge = if pointer_position() == Some(at) {
        let metric = |index| unsafe { GetSystemMetrics(index) };
        nudge_point(
            at,
            metric(SM_XVIRTUALSCREEN),
            metric(SM_YVIRTUALSCREEN),
            metric(SM_CXVIRTUALSCREEN),
            metric(SM_CYVIRTUALSCREEN),
        )
    } else {
        None
    };
    let start = Instant::now();
    let deadline = Dispatch::current().limit(start + POINTER_MOVE_CONFIRM_TIMEOUT);
    confirm_popup_pointer_move(at, nudge, |point| {
        send_and_confirm_pointer_move(point, start, deadline)
    })
}

fn button_flags(button: &str) -> (MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS) {
    match button {
        "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        _ => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
    }
}

/// The button work of a click.
pub(crate) struct Press<'a> {
    pub button: &'a str,
    pub count: usize,
    pub modifiers: &'a [String],
}

impl<'a> From<&'a Click> for Press<'a> {
    fn from(click: &'a Click) -> Self {
        Self {
            button: &click.button,
            count: click.count,
            modifiers: &click.modifiers,
        }
    }
}

fn press_at(at: (i32, i32), press: Press<'_>) -> Result<()> {
    let dispatch = Dispatch::current();
    dispatch.admit()?;
    let held = HeldKeys::press(press.modifiers)?;
    // Only the move record carries absolute coordinates. Button-only records
    // act at the current pointer position; adding ABSOLUTE to them can prevent
    // retained-mode controls from seeing the press.
    let (down, up) = button_flags(press.button);
    let events = [
        at_point(at, MOUSEEVENTF_MOVE),
        mouse_input((0, 0), 0, down),
        mouse_input((0, 0), 0, up),
    ];
    for i in 0..press.count.max(1) {
        if i > 0 {
            sleep(pacing::multi_click_gap());
        }
        if i == 0 {
            dispatch.admit()?;
        }
        if dispatch.admit().is_err() || !insert(&events) {
            let detail = format!("only {i} of {} clicks were sent", press.count.max(1));
            return Err(Refusal::uncertain(detail).into());
        }
    }
    held.release()
}

fn probe_click_point(
    front: &Fronted,
    (x, y): (i32, i32),
) -> (crate::foreground_hit::ClickHitDecision, HWND) {
    use crate::foreground_hit::{
        decide_click_hit, is_desktop_worker_class, ClickTarget, MenuOwner, PointHit,
        WIN32_MENU_CLASS,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetShellWindow, IsWindowVisible};

    let target_hwnd = front.hwnd.0 as u64;
    let target_live_pid = crate::win32::window_owner_pid(target_hwnd);
    let target_root_hwnd = root_of(front.hwnd);
    let target_root = target_root_hwnd.0 as u64;
    let target_root_pid = if target_root == target_hwnd {
        target_live_pid
    } else {
        crate::win32::window_owner_pid(target_root)
    };
    let hit_root_hwnd = root_at_point(x, y);
    let hit_root = hit_root_hwnd.0 as u64;
    let (hit_pid, hit_visible) = if hit_root == 0 {
        (None, false)
    } else if hit_root == target_root {
        (
            target_root_pid,
            target_root_pid.is_some() && unsafe { IsWindowVisible(hit_root_hwnd) }.as_bool(),
        )
    } else {
        let pid = crate::win32::window_owner_pid(hit_root);
        let visible = pid.is_some() && unsafe { IsWindowVisible(hit_root_hwnd) }.as_bool();
        (pid, visible)
    };

    let same_pid_other =
        hit_root != 0 && hit_root != target_root && hit_visible && hit_pid == target_root_pid;
    let is_shell_window =
        same_pid_other && target_root != 0 && unsafe { GetShellWindow() } == target_root_hwnd;
    let class_name = if same_pid_other {
        crate::input::delivery::read_class_name(hit_root)
    } else {
        String::new()
    };
    let has_shell_defview = is_shell_window
        && is_desktop_worker_class(&class_name)
        && crate::win32::has_shell_defview_child(hit_root);
    let active_menu_owner = if same_pid_other && class_name == WIN32_MENU_CLASS {
        crate::win32::active_menu_owner_root(hit_root).and_then(|owner_root| {
            let owner_pid = crate::win32::window_owner_pid(owner_root)?;
            let is_desktop_worker_host =
                is_shell_window && crate::win32::is_desktop_worker_host(owner_root);
            Some(MenuOwner {
                root: owner_root,
                pid: owner_pid,
                is_desktop_worker_host,
            })
        })
    } else {
        None
    };

    let decision = decide_click_hit(
        ClickTarget {
            root: target_root,
            pid: front.target.pid,
            is_shell_window,
        },
        target_live_pid,
        target_root_pid,
        PointHit {
            root: hit_root,
            pid: hit_pid,
            visible: hit_visible,
            class_name: &class_name,
            has_shell_defview,
            active_menu_owner,
        },
        |hwnd| {
            let owner = crate::win32::window_owner(hwnd)?;
            let pid = crate::win32::window_owner_pid(owner)?;
            Some((owner, pid))
        },
    );
    (decision, hit_root_hwnd)
}

fn click_hit_result(
    front: &Fronted,
    at: (i32, i32),
    decision: crate::foreground_hit::ClickHitDecision,
) -> Result<()> {
    match decision {
        crate::foreground_hit::ClickHitDecision::Allow => Ok(()),
        crate::foreground_hit::ClickHitDecision::TargetUnavailable => {
            Err(foreground_refused(front.hwnd, "the window closed").into())
        }
        crate::foreground_hit::ClickHitDecision::Occluded { cover } => {
            let label = (cover != 0).then(|| window_label(HWND(cover as *mut _)));
            Err(crate::foreground_hit::occluded_click_refusal(
                front.target.pid,
                front.hwnd.0 as u64,
                at,
                cover,
                label.as_deref(),
            )
            .into())
        }
    }
}

fn await_click_point_owned(front: &Fronted, at: (i32, i32)) -> Result<HWND> {
    let deadline = Dispatch::current().limit(Instant::now() + DRAG_START_HIT_TEST_TIMEOUT);
    let step = Duration::from_millis(15);
    let mut hit_root = HWND::default();
    let decision = crate::foreground_hit::wait_for_click_hit(
        || Dispatch::current().check(),
        || {
            let (decision, root) = probe_click_point(front, at);
            hit_root = root;
            decision
        },
        |read| desktop().await_fact(deadline, step, step, read),
    )?;
    click_hit_result(front, at, decision)?;
    Ok(hit_root)
}

/// A click in the window that is in front, through the system input queue,
/// which Chromium and retained-mode frameworks such as WPF read (#1623).
pub(crate) fn click(front: &Fronted, at: (i32, i32), press: Press<'_>) -> Result<()> {
    let refused = |detail: String| foreground_refused(front.hwnd, detail);
    let mut clip = RECT::default();
    let clip = unsafe { GetClipCursor(&mut clip) }.ok().map(|()| clip);
    if cursor_clip_excludes_point(clip, at.0, at.1) {
        return Err(refused(format!("the pointer is clipped away from {at:?}")).into());
    }
    // SendInput mouse events go to whichever window is on top at `at`, not to
    // GetForegroundWindow(). The shell desktop (Progman / WorkerW) holds focus
    // while staying behind ordinary windows, and an ordinary window stays
    // behind an always-on-top window. Verify point ownership before moving the
    // cursor or sending any mouse input (#10704).
    let hit_root = await_click_point_owned(front, at)?;
    // What the click opens, as opposed to what was there before it.
    let visible = crate::win32::visible_windows(front.target.pid);
    let pointer = BorrowedPointer::take();
    let misplaced = || refused(format!("Windows did not place the pointer at {at:?}"));
    if is_winui_popup_hwnd(hit_root) {
        match move_pointer_for_winui_popup(at) {
            Ok(true) => {}
            Ok(false) => {
                pointer.give_back(at, Duration::ZERO);
                return Err(misplaced().into());
            }
            Err(err) => {
                pointer.give_back(at, Duration::ZERO);
                return Err(err);
            }
        }
    } else {
        // Windows can clamp a successful move if the clip changes. A displaced
        // pointer may now belong to the user, so leave it where it is.
        let _ = unsafe { SetCursorPos(at.0, at.1) };
        if pointer_position() != Some(at) {
            return Err(misplaced().into());
        }
    }
    let (decision, _) = probe_click_point(front, at);
    if let Err(err) = click_hit_result(front, at, decision) {
        pointer.give_back(at, Duration::ZERO);
        return Err(err);
    }
    let sent = press_at(at, press);
    pointer.give_back(at, Duration::from_millis(120));
    sent?;
    let now = unsafe { GetForegroundWindow() };
    if crate::win32::foreground_after_click_matches(front.target, &visible, now.0 as u64) {
        return Ok(());
    }
    let detail = format!(
        "the click was sent, and {}, which the window did not open, is in front now",
        window_label(now)
    );
    let refusal = Refusal::uncertain(detail).reason("foreground_changed");
    Err(refusal.target(front.target.pid, front.hwnd.0 as u64).into())
}

/// A click at a screen point. Windows routes it and owns any focus change, as
/// for a physical click, and the pointer stays where it clicked.
pub(crate) fn click_desktop(hwnd: u64, at: (i32, i32), press: Press<'_>) -> Result<()> {
    refuse_uipi(hwnd)?;
    if is_winui_popup_hwnd(HWND(hwnd as *mut _)) {
        if !move_pointer_for_winui_popup(at)? {
            return Err(Refusal::new(
                RefusalCode::ForegroundUnavailable,
                format!("Windows did not place the pointer at {at:?}"),
            )
            .into());
        }
    } else {
        let _ = unsafe { SetCursorPos(at.0, at.1) };
    }
    press_at(at, press)
}

/// A click through the system input queue in a window that stays inactive.
pub(crate) fn click_raised(hwnd: u64, at: (i32, i32), press: Press<'_>) -> Result<()> {
    let raised = Raised::new(hwnd)?;
    let pointer = BorrowedPointer::take();
    let _ = unsafe { SetCursorPos(at.0, at.1) };
    let sent = press_at(at, press);
    drop(raised);
    pointer.give_back(at, Duration::ZERO);
    sent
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

/// Press, move and release through the system input queue, which updates the
/// `GetKeyState` that WPF's Thumb and others poll while they drag. The
/// modifiers are held from before the press until after the release (Excel's
/// Ctrl-drag copy). A drag cut short goes back to its start without them, so
/// that nothing is dropped on the way.
fn drag_along(path: &DragPath, drag: &Drag) -> Result<()> {
    let slop = |metric| f64::from(unsafe { GetSystemMetrics(metric) }.max(1));
    let length = Duration::from_millis(drag.duration_ms);
    let pause = path.pause(length);
    let (from, to) = (whole(path.at(0.0)), whole(path.at(1.0)));
    let (down, up) = button_flags(&drag.button);
    let dispatch = Dispatch::current();
    let pointer = BorrowedPointer::take();
    let held = HeldKeys::press(&drag.modifiers)?;
    let dragging = dispatch.drag(length);
    dispatch.admit()?;
    // The pointer is moved by absolute MOUSEEVENTF_MOVE events alone, never by
    // SetCursorPos: that repositions the cursor outside the pointer input
    // stack, so the SendInput move after it has no delta and Windows drops it.
    // WinUI 3 content reads only that pointer stream (WM_POINTERUPDATE), and
    // would get a press and a release with no motion in between.
    // Records insert in order, so a short prelude never pressed the button.
    if !insert(&[at_point(from, MOUSEEVENTF_MOVE), at_point(from, down)]) {
        bail!("SendInput did not press the button");
    }
    let mut moved = true;
    for point in path
        .clone()
        .past((slop(SM_CXDRAG), slop(SM_CYDRAG)))
        .points()
    {
        if dispatch.admit().is_err() || !insert(&[at_point(whole(point), MOUSEEVENTF_MOVE)]) {
            moved = false;
            break;
        }
        sleep(pause);
    }
    // The button is held at this point, so always attempt the release.
    let send = |event| insert(&[event]) || insert(&[event]);
    let (released, keys) = if moved {
        let released = send(at_point(to, up));
        // A target that samples live key state while it handles the release
        // must still see the modifiers held.
        sleep(Duration::from_millis(40));
        (released, held.release())
    } else {
        let keys = held.release();
        send(at_point(from, MOUSEEVENTF_MOVE));
        sleep(CUT_SETTLE);
        (send(at_point(from, up)), keys)
    };
    drop(dragging);
    if !released {
        // Moving while the button might still be down continues the drag.
        return Err(Refusal::uncertain("the mouse button may still be held").into());
    }
    if let Some(at) = pointer_position() {
        pointer.give_back(at, Duration::ZERO);
    }
    keys?;
    if !moved {
        return Err(Refusal::uncertain("the drag was cut short, and the button released").into());
    }
    Ok(())
}

/// How long the drag waits for the activated target to own its start point.
/// Activation reorders windows synchronously in the common case.
const DRAG_START_HIT_TEST_TIMEOUT: Duration = Duration::from_millis(150);

/// A drag in the window that is in front. The press goes to whichever window
/// owns the start point, so another one there refuses it.
pub(crate) fn drag(front: &Fronted, path: &DragPath, drag: &Drag) -> Result<()> {
    let (x, y) = whole(path.at(0.0));
    let step = Duration::from_millis(15);
    let uncovered = || unsafe { target_visible_at_point(front.hwnd, x, y) }.then_some(());
    desktop()
        .await_fact(
            Instant::now() + DRAG_START_HIT_TEST_TIMEOUT,
            step,
            step,
            uncovered,
        )
        .ok_or_else(|| {
            let cover = root_of(unsafe { WindowFromPoint(POINT { x, y }) });
            let detail = format!("{} covers the start of the drag", window_label(cover));
            Refusal::new(RefusalCode::TargetOccluded, detail)
                .target(front.target.pid, front.hwnd.0 as u64)
        })?;
    drag_along(path, drag)
}

/// A drag of whatever is visible at the start point.
pub(crate) fn drag_desktop(hwnd: u64, path: &DragPath, drag: &Drag) -> Result<()> {
    let _raised = Raised::new(hwnd)?;
    drag_along(path, drag)
}

/// Standard wheel notch delta. A `mouseData` value of `±WHEEL_DELTA` is one
/// detent of the physical mouse wheel.
const WHEEL_DELTA: i32 = 120;

/// Turn the wheel at a screen point. Windows routes it to the window under the
/// pointer, not to the foreground one. Positive ticks scroll up, or right.
pub(crate) fn wheel(at: (i32, i32), ticks: i32, horizontal: bool) -> Result<()> {
    let flag = if horizontal {
        MOUSEEVENTF_HWHEEL
    } else {
        MOUSEEVENTF_WHEEL
    };
    let pointer = BorrowedPointer::take();
    let _ = unsafe { SetCursorPos(at.0, at.1) };
    let sent = insert(&[mouse_input((0, 0), WHEEL_DELTA * ticks, flag)]);
    pointer.give_back(at, Duration::from_millis(20));
    anyhow::ensure!(sent, "SendInput did not insert the wheel event");
    Ok(())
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
    let root = root_at_point(x, y);
    if root.0.is_null() {
        bail!("no window under screen point ({x},{y})");
    }
    Ok(root.0 as u64)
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
    let top = root_of(hwnd);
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
mod pointer_move_tests {
    use super::{
        confirm_pointer_position, confirm_popup_pointer_move, is_winui_popup_class,
        is_winui_popup_class_utf16, nudge_point,
    };

    const TARGET: (i32, i32) = (-80, 300);

    #[test]
    fn popup_move_confirms_nudge_before_returning_to_target() {
        let nudge = (-81, 300);
        let mut steps = Vec::new();
        let ok = confirm_popup_pointer_move::<()>(TARGET, Some(nudge), |point| {
            steps.push(point);
            Ok(true)
        });
        assert_eq!(ok, Ok(true));
        assert_eq!(steps, vec![nudge, TARGET]);

        let mut blocked_outbound = Vec::new();
        let blocked = confirm_popup_pointer_move::<()>(TARGET, Some(nudge), |point| {
            blocked_outbound.push(point);
            Ok(false)
        });
        assert_eq!(blocked, Ok(false));
        assert_eq!(blocked_outbound, vec![nudge]);

        let mut blocked_return = Vec::new();
        let ret = confirm_popup_pointer_move::<()>(TARGET, Some(nudge), |point| {
            blocked_return.push(point);
            Ok(point == nudge)
        });
        assert_eq!(ret, Ok(false));
        assert_eq!(blocked_return, vec![nudge, TARGET]);

        let cancelled = confirm_popup_pointer_move(TARGET, Some(nudge), |_| Err("cancelled"));
        assert_eq!(cancelled, Err("cancelled"));

        let mut direct = Vec::new();
        let no_nudge = confirm_popup_pointer_move::<()>(TARGET, None, |point| {
            direct.push(point);
            Ok(true)
        });
        assert_eq!(no_nudge, Ok(true));
        assert_eq!(direct, vec![TARGET]);
    }

    #[test]
    fn only_the_winui_popup_class_needs_pointer_input() {
        for (class, expected) in [
            ("Microsoft.UI.Content.PopupWindowSiteBridge", true),
            ("Microsoft.UI.Content.PopupWindowSiteBridgE", false),
            ("WinUIDesktopWin32WindowClass", false),
            ("CabinetWClass", false),
            ("Chrome_WidgetWin_1", false),
            ("STATIC", false),
            ("", false),
        ] {
            let wide: Vec<_> = class.encode_utf16().collect();
            assert_eq!(is_winui_popup_class(class), expected, "{class}");
            assert_eq!(is_winui_popup_class_utf16(&wide), expected, "{class}");
        }
    }

    #[test]
    fn nudge_stays_inside_the_virtual_desktop() {
        assert_eq!(nudge_point((-8, 9), -10, 0, 20, 10), Some((-9, 9)));
        assert_eq!(nudge_point((-10, 0), -10, 0, 20, 10), Some((-9, 0)));
        assert_eq!(nudge_point((4, 3), 4, -2, 1, 6), Some((4, 2)));
        assert_eq!(nudge_point((4, -2), 4, -2, 1, 6), Some((4, -1)));
        assert_eq!(nudge_point((4, -2), 4, -2, 1, 1), None);
    }

    #[test]
    fn confirmed_pointer_does_not_wait() {
        let result = confirm_pointer_position::<()>(
            TARGET,
            || Ok(()),
            || Some(TARGET),
            || panic!("already at target"),
        );
        assert_eq!(result, Ok(true));
    }

    #[test]
    fn confirmation_retries_stale_reads_until_the_pointer_arrives() {
        let mut positions = [Some((0, 0)), None, Some(TARGET)].into_iter();
        let mut waits = 0;
        let result = confirm_pointer_position::<()>(
            TARGET,
            || Ok(()),
            || positions.next().unwrap(),
            || {
                waits += 1;
                true
            },
        );
        assert_eq!(result, Ok(true));
        assert_eq!(waits, 2);
    }

    #[test]
    fn confirmation_checks_the_last_position_at_timeout() {
        for (last, expected) in [(Some((0, 0)), false), (None, false), (Some(TARGET), true)] {
            let mut positions = [None, Some((0, 0)), last].into_iter();
            let mut steps = [true, false].into_iter();
            let result = confirm_pointer_position::<()>(
                TARGET,
                || Ok(()),
                || positions.next().unwrap(),
                || steps.next().unwrap(),
            );
            assert_eq!(result, Ok(expected));
            assert!(positions.next().is_none());
        }
    }

    #[test]
    fn cancellation_precedes_even_an_immediate_match() {
        let result = confirm_pointer_position(
            TARGET,
            || Err("cancelled"),
            || Some(TARGET),
            || panic!("cancelled before waiting"),
        );
        assert_eq!(result, Err("cancelled"));
    }

    #[test]
    fn cancellation_stops_confirmation_before_another_read() {
        for keep_waiting in [true, false] {
            let mut checks = [Ok(()), Err("cancelled")].into_iter();
            let mut reads = 0;
            let result = confirm_pointer_position(
                TARGET,
                || checks.next().unwrap(),
                || {
                    reads += 1;
                    (reads > 1).then_some(TARGET)
                },
                || keep_waiting,
            );
            assert_eq!(result, Err("cancelled"));
            assert_eq!(reads, 1);
        }
    }
}

#[cfg(test)]
mod cursor_restore_tests {
    use super::still_at;

    #[test]
    fn restore_only_while_the_cursor_remains_at_the_injected_point() {
        assert!(still_at((-98, 198), (-100, 200)));
        assert!(!still_at((-97, 200), (-100, 200)));
        assert!(!still_at((-100, 203), (-100, 200)));
        assert!(!still_at((i32::MIN, 0), (i32::MAX, 0)));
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
mod posted_click_tests {
    use super::{post_click_on, posted_press_message};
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
}

#[cfg(test)]
mod ole_drag_tests {
    use super::post_drag;
    use cua_driver_core::drag_path::DragPath;
    use cua_driver_core::os::Effect;
    use cua_driver_core::os::{Drag, Refusal};
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    use windows::core::{implement, w, BOOL, HRESULT};
    use windows::Win32::Foundation::{
        DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, HWND, LPARAM, LRESULT,
        S_OK, WPARAM,
    };
    use windows::Win32::System::Com::IDataObject;
    use windows::Win32::System::Ole::{
        DoDragDrop, IDropSource, IDropSource_Impl, OleInitialize, DROPEFFECT, DROPEFFECT_COPY,
    };
    use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
    use windows::Win32::UI::Shell::SHCreateDataObject;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, PeekMessageW, RegisterClassW, MSG,
        PM_REMOVE, WINDOW_EX_STYLE, WM_LBUTTONDOWN, WM_MOUSEMOVE, WNDCLASSW, WS_POPUP,
    };

    /// The message that starts the drag, once per arming.
    static START: AtomicU32 = AtomicU32::new(0);
    static ARMED: AtomicBool = AtomicBool::new(false);
    static ENDED: AtomicI32 = AtomicI32::new(0);

    /// Decides like a WinForms drag source.
    #[implement(IDropSource)]
    struct Source;

    impl IDropSource_Impl for Source_Impl {
        fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
            match (escape.as_bool(), keys.0 & MK_LBUTTON.0 != 0) {
                (true, _) => DRAGDROP_S_CANCEL,
                (false, false) => DRAGDROP_S_DROP,
                (false, true) => S_OK,
            }
        }

        fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
            DRAGDROP_S_USEDEFAULTCURSORS
        }
    }

    /// A source that starts OLE drag and drop on press, as in cua#11846, or
    /// on the first move with the button held, as threshold-based sources do.
    unsafe extern "system" fn source_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        let held = w.0 as u32 & MK_LBUTTON.0 != 0;
        if m == START.load(Ordering::Acquire) && held && ARMED.swap(false, Ordering::AcqRel) {
            let data: IDataObject = SHCreateDataObject(None, None, None).expect("data object");
            let mut effect = DROPEFFECT::default();
            let ended = DoDragDrop(
                &data,
                &IDropSource::from(Source),
                DROPEFFECT_COPY,
                &mut effect,
            );
            ENDED.store(ended.0, Ordering::Release);
            return LRESULT(0);
        }
        DefWindowProcW(h, m, w, l)
    }

    #[test]
    #[ignore = "runs an OLE drag loop on the interactive desktop"]
    fn posted_drag_cancels_ole_drag_and_drop_instead_of_dropping() {
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let pump_stop = stop.clone();
        let (tx, rx) = mpsc::channel();
        let pump = std::thread::spawn(move || unsafe {
            OleInitialize(None).expect("OLE");
            let class = WNDCLASSW {
                lpfnWndProc: Some(source_proc),
                lpszClassName: w!("CuaOleDragSource"),
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&class), 0);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class.lpszClassName,
                w!(""),
                WS_POPUP,
                -32000,
                -32000,
                100,
                100,
                None,
                None,
                None,
                None,
            )
            .expect("source window");
            tx.send(hwnd.0 as u64).unwrap();
            let mut msg = MSG::default();
            while !pump_stop.load(Ordering::Acquire) {
                if PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                } else {
                    std::thread::yield_now();
                }
            }
        });
        let hwnd = rx.recv().unwrap();
        // A zero-length drag leaves a move-started loop the least time to
        // appear before the release.
        for start in [WM_LBUTTONDOWN, WM_MOUSEMOVE] {
            START.store(start, Ordering::Release);
            ENDED.store(0, Ordering::Release);
            ARMED.store(true, Ordering::Release);
            let drag = Drag {
                path: DragPath::through(vec![(-31990., -31950.), (-31910., -31950.)], 8),
                button: "left".into(),
                modifiers: vec![],
                duration_ms: 0,
            };
            // Assert before joining: a loop that never ended would hang the join.
            let error = post_drag(hwnd, &drag.path, &drag).expect_err("the drag was refused");
            let refusal = error.downcast::<Refusal>().expect("a refusal");
            let fault = refusal.fault().expect("a fault");
            assert_eq!(
                refusal.code(),
                "background_unavailable",
                "start 0x{start:x}"
            );
            assert_eq!(fault.reason, Some("drag_and_drop_session"));
            assert_eq!(fault.effect, Effect::Uncertain);
            let deadline = Instant::now() + Duration::from_secs(5);
            while ENDED.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
                std::thread::yield_now();
            }
            assert_eq!(ENDED.load(Ordering::Acquire), DRAGDROP_S_CANCEL.0);
        }
        stop.store(true, Ordering::Release);
        pump.join().unwrap();
    }
}

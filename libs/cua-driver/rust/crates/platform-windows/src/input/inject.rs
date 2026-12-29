// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background pointer input by injection: a synthetic pen or touch contact
//! that Windows routes to whatever window is under a screen point, without a
//! foreground swap and without the user's mouse pointer.
//!
//! Chromium, Electron, GTK and WPF content ignores posted `WM_*BUTTON`
//! messages: its input arrives through the *system input queue*, not the
//! per-window message queue. Injected contacts go through that queue, and the
//! OS promotes them to `WM_*BUTTON` for legacy Win32 windows that don't
//! consume `WM_POINTER`. A contact on an *inactive* top-level window can still
//! activate it, which [`NoActivateGuard`] prevents. The driver never raises
//! the target to win the hit test: a covered point is refused, and the caller
//! can choose foreground delivery.

use super::refuse_uipi;
use anyhow::{bail, Result};
use core::ffi::c_void;
use cua_driver_core::desktop_state::{desktop, Dispatch, Worker};
use cua_driver_core::drag_path::DragPath;
use cua_driver_core::{
    action_record::EscalationKind,
    os::{Drag, Refusal, RefusalCode},
};
use std::sync::Mutex;
use std::thread::sleep;
use std::time::Duration;

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Controls::{
    CreateSyntheticPointerDevice, DestroySyntheticPointerDevice, HSYNTHETICPOINTERDEVICE,
    POINTER_FEEDBACK_DEFAULT, POINTER_TYPE_INFO, POINTER_TYPE_INFO_0,
};
use windows::Win32::UI::Input::Pointer::{
    InjectSyntheticPointerInput, POINTER_FLAGS, POINTER_FLAG_DOWN, POINTER_FLAG_INCONTACT,
    POINTER_FLAG_INRANGE, POINTER_FLAG_UP, POINTER_FLAG_UPDATE, POINTER_INFO, POINTER_PEN_INFO,
    POINTER_TOUCH_INFO,
};
use windows::Win32::UI::Shell::{IVirtualDesktopManager, VirtualDesktopManager};
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetCursorPos, GetForegroundWindow, GetWindowLongPtrW, IsWindow, SetCursorPos,
    SetWindowLongPtrW, WindowFromPoint, GA_ROOT, GWL_EXSTYLE, POINTER_INPUT_TYPE, PT_PEN, PT_TOUCH,
    WS_EX_NOACTIVATE,
};

/// RAII guard that makes a specific target window **unable to become the
/// foreground/active window** for the duration of an actuation, by adding the
/// `WS_EX_NOACTIVATE` extended style to its top-level window.
///
/// Why this and not a global foreground-lock: our own injected/posted input
/// (or a UIA-Invoke) legitimizes the target's foreground claim, so even a
/// maxed `SPI_*FOREGROUNDLOCKTIMEOUT` won't stop the steal. `WS_EX_NOACTIVATE`
/// is categorical — Windows refuses to activate the window *at all* (clicks,
/// `SetForegroundWindow(self)` from WPF/XAML/Tauri handlers, mouse-activate) —
/// while the window still RECEIVES the click/key. It is per-window (no session
/// side effects) and reversed on drop. Covers the self-activation that the
/// EnableWindow/UWP bypass cannot (WPF `UIElement.Focus()`→SetForegroundWindow).
///
/// Not armed on a window parked on another Task View desktop (Win+Ctrl+D):
/// toggling the style re-registers its taskbar button, and the shell files it
/// under the desktop the user is viewing, so it lands there still cloaked
/// (#5711).
pub struct NoActivateGuard {
    // Store the handle as an integer so the guard is `Send` and can be held
    // across `.await` in the async tools.
    root_addr: isize,
    applied: bool,
}

impl NoActivateGuard {
    /// Arm on the top-level (GA_ROOT) ancestor of `hwnd`.
    pub fn arm(hwnd: HWND) -> Self {
        Self::arm_now(hwnd).0
    }

    /// Removing WS_EX_NOACTIVATE after the previous action can briefly leave a
    /// visible window without a Task View assignment. Wait for Explorer to
    /// register it before the next action. Never sleep while holding a style
    /// change and never move a window between desktops.
    pub(crate) async fn for_action(window: u64) -> Result<Self> {
        let (guard, assignment) = Self::arm_now(HWND(window as *mut _));
        if assignment != Desktop::Pending {
            return Ok(guard);
        }
        let root = guard.root_addr as u64;
        let Some(pid) = crate::win32::window_owner_pid(root) else {
            bail!("background window closed");
        };
        let end = std::time::Instant::now() + Duration::from_millis(80);
        while std::time::Instant::now() < end {
            let before = desktop().snapshot();
            desktop()
                .changed_since(
                    before,
                    end.saturating_duration_since(std::time::Instant::now()),
                )
                .await;
            Dispatch::current().check()?;
            if crate::win32::window_owner_pid(root) != Some(pid)
                || root_window(HWND(window as *mut _)).0 as u64 != root
            {
                bail!("background window changed");
            }
            match Self::arm_now(HWND(root as *mut _)) {
                (guard, Desktop::Current) => return Ok(guard),
                (_, Desktop::Other) => bail!("background window changed desktops"),
                (_, Desktop::Pending) => {}
            }
        }
        bail!("Windows has not assigned the background window to a desktop")
    }

    fn arm_now(hwnd: HWND) -> (Self, Desktop) {
        let root = root_window(hwnd);
        let mut guard = Self {
            root_addr: root.0 as isize,
            applied: false,
        };
        unsafe {
            let want = WS_EX_NOACTIVATE.0 as isize;
            if GetWindowLongPtrW(root, GWL_EXSTYLE) & want != 0 {
                return (guard, Desktop::Current);
            }
            let desktop = task_view_desktop(root);
            if desktop != Desktop::Current {
                return (guard, desktop);
            }
            // Re-read after the shell query. Preserve unrelated style changes
            // and never take ownership of a bit already set by the application.
            let prev = GetWindowLongPtrW(root, GWL_EXSTYLE);
            if prev & want == 0 {
                SetWindowLongPtrW(root, GWL_EXSTYLE, prev | want);
                // Cross-process writes can be denied by UIPI.
                guard.applied = GetWindowLongPtrW(root, GWL_EXSTYLE) & want != 0;
            }
        }
        (guard, Desktop::Current)
    }
}

fn root_window(hwnd: HWND) -> HWND {
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    if root.0.is_null() {
        hwnd
    } else {
        root
    }
}

impl Drop for NoActivateGuard {
    fn drop(&mut self) {
        if self.applied {
            unsafe {
                let root = HWND(self.root_addr as *mut _);
                let current = GetWindowLongPtrW(root, GWL_EXSTYLE);
                let noactivate = WS_EX_NOACTIVATE.0 as isize;
                // Clear only the bit this guard added. Restoring the full
                // captured value can clobber unrelated style changes the app
                // made while the background action was in flight.
                SetWindowLongPtrW(root, GWL_EXSTYLE, current & !noactivate);
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Desktop {
    Current,
    Other,
    Pending,
}

fn classify_desktop(on_current: bool, unassigned: bool, cloaked: Option<bool>) -> Desktop {
    if on_current {
        Desktop::Current
    } else if unassigned && cloaked == Some(false) {
        Desktop::Pending
    } else {
        Desktop::Other
    }
}

/// A successful negative answer with an empty desktop ID can be transient.
/// Retain the existing no-shell behavior when the manager is unavailable.
fn task_view_desktop(root: HWND) -> Desktop {
    use windows::core::GUID;
    use windows::Win32::System::Com::CoUninitialize;
    use windows::Win32::UI::WindowsAndMessaging::IsWindowVisible;
    unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED);
        let desktop =
            CoCreateInstance::<_, IVirtualDesktopManager>(&VirtualDesktopManager, None, CLSCTX_ALL)
                .map_or(Desktop::Current, |manager| {
                    let current = manager
                        .IsWindowOnCurrentVirtualDesktop(root)
                        .map_or(true, |on| on.as_bool());
                    let unassigned = !current
                        && IsWindowVisible(root).as_bool()
                        && manager
                            .GetWindowDesktopId(root)
                            .is_ok_and(|id| id == GUID::zeroed());
                    let cloaked = if unassigned {
                        crate::win32::windows::window_is_cloaked(root)
                    } else {
                        None
                    };
                    classify_desktop(current, unassigned, cloaked)
                });
        if init.is_ok() {
            CoUninitialize();
        }
        desktop
    }
}

/// PEN_FLAG_BARREL (winuser.h) — pen barrel button held == secondary (right)
/// button. `penFlags` is a raw u32 in the bindings, so use the literal.
const PEN_FLAG_BARREL: u32 = 0x00000001;

/// `InjectSyntheticPointerInput` measures `ptPixelLocation` from the top-left
/// corner of the virtual desktop, not from the primary monitor's origin like
/// every other screen coordinate. On a layout with a monitor left of (or above)
/// the primary, passing screen coordinates through unchanged lands the input
/// `SM_XVIRTUALSCREEN`/`SM_YVIRTUALSCREEN` pixels away, on another monitor.
/// See #1981.
fn screen_to_injection_point(sx: i32, sy: i32, virtual_left: i32, virtual_top: i32) -> (i32, i32) {
    (
        sx.saturating_sub(virtual_left),
        sy.saturating_sub(virtual_top),
    )
}

/// [`screen_to_injection_point`] against the live virtual-desktop origin.
fn injection_point(sx: i32, sy: i32) -> (i32, i32) {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    };
    let (left, top) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
        )
    };
    screen_to_injection_point(sx, sy, left, top)
}

/// One frame of a contact at a screen point. A pen with its barrel button held
/// is the secondary (right) button.
fn packet(
    kind: POINTER_INPUT_TYPE,
    barrel: bool,
    flags: POINTER_FLAGS,
    (x, y): (i32, i32),
) -> POINTER_TYPE_INFO {
    let (x, y) = injection_point(x, y);
    let pointer = POINTER_INFO {
        pointerType: kind,
        pointerFlags: flags,
        ptPixelLocation: POINT { x, y },
        ..Default::default()
    };
    let contact = RECT {
        left: x - 2,
        top: y - 2,
        right: x + 2,
        bottom: y + 2,
    };
    let info = if kind == PT_PEN {
        POINTER_TYPE_INFO_0 {
            penInfo: POINTER_PEN_INFO {
                pointerInfo: pointer,
                penFlags: if barrel { PEN_FLAG_BARREL } else { 0 },
                pressure: 512,
                ..Default::default()
            },
        }
    } else {
        POINTER_TYPE_INFO_0 {
            touchInfo: POINTER_TOUCH_INFO {
                pointerInfo: pointer,
                rcContact: contact,
                rcContactRaw: contact,
                pressure: 512,
                ..Default::default()
            },
        }
    };
    POINTER_TYPE_INFO {
        r#type: kind,
        Anonymous: info,
    }
}

fn device(kind: POINTER_INPUT_TYPE) -> Result<HSYNTHETICPOINTERDEVICE> {
    unsafe { CreateSyntheticPointerDevice(kind, 1, POINTER_FEEDBACK_DEFAULT) }
        .map_err(|error| anyhow::anyhow!("CreateSyntheticPointerDevice: {error}"))
}

/// A synthetic pen, for one gesture. Reuse it for every tap: creating the next
/// device in quick succession fails (#1984).
struct Pen(HSYNTHETICPOINTERDEVICE);

impl Drop for Pen {
    fn drop(&mut self) {
        unsafe { DestroySyntheticPointerDevice(self.0) };
    }
}

/// The input went out in part, so it may have reached the target.
fn interrupted(error: windows::core::Error) -> Refusal {
    Refusal::uncertain(format!("InjectSyntheticPointerInput: {error}"))
}

/// The injected gesture's target, held inactive behind the front window.
struct Behind {
    hwnd: HWND,
    front: HWND,
    barrel: bool,
    _still: NoActivateGuard,
    _worker: Worker,
}

impl Behind {
    fn hold(target: u64, at: (i32, i32), button: &str) -> Result<Self> {
        let hwnd = HWND(target as *mut _);
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            bail!(Refusal::new(
                RefusalCode::WindowNotFound,
                "the window closed"
            ));
        }
        // Injection into the queue of a higher-integrity target is blocked too.
        refuse_uipi(target)?;
        let barrel = match button {
            "left" => false,
            "right" => true,
            _ => bail!(Refusal::background(
                "an injected contact has no middle button"
            )),
        };
        if !unsafe { target_visible_at_point(hwnd, at.0, at.1) } {
            let covered = Refusal::new(
                RefusalCode::TargetOccluded,
                "another window covers the point",
            );
            bail!(covered.escalate(EscalationKind::RetryWithForegroundDelivery));
        }
        let (worker, front) = crate::focus::behind(hwnd)?;
        Ok(Self {
            hwnd,
            front,
            barrel,
            _still: NoActivateGuard::arm(hwnd),
            _worker: worker,
        })
    }
}

/// Click at a screen point with a synthetic pen. `InjectTouchInput` proved
/// unreliable for clicks on Chromium content.
pub(crate) fn inject_click(target: u64, at: (i32, i32), count: usize, button: &str) -> Result<()> {
    let behind = Behind::hold(target, at, button)?;
    let pen = Pen(device(PT_PEN)?);
    let send = |flags| unsafe {
        InjectSyntheticPointerInput(pen.0, &[packet(PT_PEN, behind.barrel, flags, at)])
    };
    let root = root_window(behind.hwnd).0 as u64;
    for i in 0..count.max(1) {
        if i > 0 {
            sleep(Duration::from_millis(70));
        }
        let live = || unsafe {
            let alive = IsWindow(Some(behind.hwnd)).as_bool()
                && target_visible_at_point(behind.hwnd, at.0, at.1);
            (alive, GetForegroundWindow().0 as u64)
        };
        Dispatch::current().admit_press(i, root, behind.front.0 as u64, live)?;
        let down = send(POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT);
        sleep(Duration::from_millis(25));
        down.and(send(POINTER_FLAG_UP)).map_err(interrupted)?;
    }
    Ok(())
}

/// True when `target`'s top-level root is the window actually visible at screen
/// point `(sx, sy)` — i.e. coordinate-routed pen/touch there would land on it
/// rather than an occluder. Used to enforce the macOS-aligned rule that a
/// `background` actuation never raises: when this is false the injection bails
/// and the tool returns `background_unavailable` (escalate to foreground).
/// The foreground SendInput drag uses the same check before its button-down.
pub(crate) unsafe fn target_visible_at_point(target: HWND, sx: i32, sy: i32) -> bool {
    let top = WindowFromPoint(POINT { x: sx, y: sy });
    if top.0.is_null() {
        return false;
    }
    let top_root = GetAncestor(top, GA_ROOT);
    let target_root = GetAncestor(target, GA_ROOT);
    !top_root.0.is_null() && top_root == target_root
}

/// True when screen point `(x, y)` lies within `hwnd`'s window rectangle.
///
/// Guards **element_index** clicks: an element's cached center can fall outside
/// its own window when the element is scrolled out of a ScrollViewer or pushed
/// off-screen (e.g. a tall form on a small display). Tapping the raw coordinate
/// then lands on whatever is actually there — the taskbar, the desktop, another
/// window — instead of the intended element. The click tool turns a `false`
/// here into a clear error rather than clicking the wrong target. Returns `true`
/// (fail-open) when the rect can't be read, so legitimate clicks are never
/// blocked by a transient query failure.
pub fn point_in_window_bounds(hwnd: u64, x: i32, y: i32) -> bool {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
    if hwnd == 0 {
        return true;
    }
    let mut r = RECT::default();
    let ok = unsafe { GetWindowRect(HWND(hwnd as *mut _), &mut r).is_ok() };
    if !ok {
        return true;
    }
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn point_in_rect(x: i32, y: i32, left: i32, top: i32, width: i32, height: i32) -> bool {
    if width <= 0 || height <= 0 {
        return false;
    }
    let (x, y, left, top, width, height) = (
        i64::from(x),
        i64::from(y),
        i64::from(left),
        i64::from(top),
        i64::from(width),
        i64::from(height),
    );
    x >= left && x < left + width && y >= top && y < top + height
}

/// True when `(x, y)` belongs to the live Windows virtual desktop.
///
/// Unlike a fixed negative-coordinate threshold, this admits every layout the
/// OS actually reports. It also rejects the iconic `(-32000, -32000)` region
/// when a transient `IsIconic` query races with UIA/GetWindowRect state.
pub fn point_on_virtual_desktop(x: i32, y: i32) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };
    unsafe {
        point_in_rect(
            x,
            y,
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

/// True when `hwnd` is minimized (iconic).
///
/// Authoritative counterpart to [`is_iconic_sentinel_point`]: the capture path
/// already refuses iconic windows outright (see `capture.rs`), and the input
/// path needs the same signal so an element action can fail loudly instead of
/// posting into the off-screen iconic region.
pub fn window_is_iconic(hwnd: u64) -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::IsIconic;
    if hwnd == 0 {
        return false;
    }
    unsafe { IsIconic(HWND(hwnd as *mut _)).as_bool() }
}

#[cfg(test)]
mod task_view_desktop_tests {
    use super::*;
    use std::time::Instant;
    use windows::core::{w, GUID};
    use windows::Win32::Foundation::{ERROR_SUCCESS, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_BINARY};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, PeekMessageW,
        RegisterClassW, ShowWindow, UnregisterClassW, MSG, PM_REMOVE, SW_SHOWNOACTIVATE,
        WINDOW_EX_STYLE, WNDCLASSW, WS_OVERLAPPEDWINDOW,
    };

    /// How long Explorer gets to act on a style change before we look.
    const SETTLE: Duration = Duration::from_millis(1500);
    /// Roughly how long a posted click burst keeps the guard armed.
    const HOLD: Duration = Duration::from_millis(100);

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    /// Pump this thread's messages until `done` holds or `timeout` passes.
    fn pump_until(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
            }
            if done() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            sleep(Duration::from_millis(20));
        }
    }

    /// Task View desktop ids as Explorer persists them (16-byte GUIDs).
    fn task_view_desktop_ids() -> Vec<GUID> {
        let mut bytes = vec![0u8; 16 * 64];
        let mut len = bytes.len() as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\VirtualDesktops"),
                w!("VirtualDesktopIDs"),
                RRF_RT_REG_BINARY,
                None,
                Some(bytes.as_mut_ptr().cast()),
                Some(&mut len),
            )
        };
        if status != ERROR_SUCCESS {
            return Vec::new();
        }
        bytes[..len as usize]
            .chunks_exact(16)
            .map(|b| {
                GUID::from_values(
                    u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
                    u16::from_le_bytes([b[4], b[5]]),
                    u16::from_le_bytes([b[6], b[7]]),
                    [b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]],
                )
            })
            .collect()
    }

    #[test]
    fn only_an_uncloaked_window_with_no_desktop_id_needs_a_recheck() {
        assert_eq!(classify_desktop(true, false, None), Desktop::Current);
        assert_eq!(classify_desktop(false, true, Some(false)), Desktop::Pending);
        assert_eq!(classify_desktop(false, false, Some(false)), Desktop::Other);
        assert_eq!(classify_desktop(false, true, Some(true)), Desktop::Other);
        assert_eq!(classify_desktop(false, true, None), Desktop::Other);
    }

    /// #5711. No public API creates a Task View desktop, so make a second one
    /// first (Win+Ctrl+D, then Win+Ctrl+Left to return):
    /// `cargo test -p platform-windows --lib task_view_desktop -- --ignored`
    #[test]
    #[ignore = "needs an interactive session with a second Task View desktop; shows a window"]
    fn guard_leaves_a_window_on_another_task_view_desktop_where_it_is() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let manager: IVirtualDesktopManager =
                CoCreateInstance(&VirtualDesktopManager, None, CLSCTX_ALL)
                    .expect("virtual desktop manager");
            let desktop_of = |hwnd: HWND| manager.GetWindowDesktopId(hwnd).unwrap_or_default();
            let instance = GetModuleHandleW(None).expect("module handle");
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance.into(),
                lpszClassName: w!("CuaNoActivateTaskViewDesktop"),
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&class), 0, "register window class");
            // A plain unowned top-level window has a taskbar button that
            // WS_EX_NOACTIVATE takes away. WS_EX_APPWINDOW would pin it and hide
            // the bug.
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class.lpszClassName,
                w!("cua NoActivateGuard Task View desktop test"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                320,
                200,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .expect("create window");
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let registered = pump_until(Duration::from_secs(3), || {
                desktop_of(hwnd) != GUID::zeroed()
            });
            assert!(
                registered,
                "the shell assigned the window a Task View desktop"
            );
            let current = desktop_of(hwnd);
            let other = task_view_desktop_ids()
                .into_iter()
                .find(|id| *id != current)
                .expect("a second Task View desktop (Win+Ctrl+D, then Win+Ctrl+Left)");

            manager
                .MoveWindowToDesktop(hwnd, &other)
                .expect("move the test's own window to the other desktop");
            assert!(
                pump_until(Duration::from_secs(3), || desktop_of(hwnd) == other),
                "the window reached the other desktop"
            );
            // Explorer reports the new desktop before it finishes the move; a
            // style change in that window doesn't reproduce the bug.
            pump_until(SETTLE, || false);
            // Hold the guard across a pumped interval, as an actuation does, so
            // Explorer observes the style while it is set.
            let guard = NoActivateGuard::arm(hwnd);
            pump_until(HOLD, || false);
            drop(guard);
            pump_until(SETTLE, || false);
            let landed = desktop_of(hwnd);

            // Back on the user's desktop, the guard still applies.
            manager
                .MoveWindowToDesktop(hwnd, &current)
                .expect("move the window back to the user's desktop");
            assert!(
                pump_until(Duration::from_secs(3), || desktop_of(hwnd) == current),
                "the window returned to the user's desktop"
            );
            let guard = NoActivateGuard::arm(hwnd);
            let armed = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) & WS_EX_NOACTIVATE.0 as isize;
            drop(guard);

            DestroyWindow(hwnd).expect("destroy window");
            UnregisterClassW(class.lpszClassName, Some(instance.into())).expect("unregister class");
            assert_eq!(landed, other, "the guard took the window off its desktop");
            assert_ne!(armed, 0, "on the user's desktop the guard still applies");
        }
    }
}

/// The pen and touch devices differ in lifetime and cadence, but both must stop
/// moving on interruption and lift at the last accepted point.
fn stroke(
    send: impl Fn(POINTER_FLAGS, (i32, i32)) -> windows::core::Result<()>,
    path: &DragPath,
    steps: usize,
    interval: Duration,
) -> Result<()> {
    let whole = |(x, y): (f64, f64)| (x.round() as i32, y.round() as i32);
    let path = path.with_steps(steps);
    let dispatch = Dispatch::current();
    let held = POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT;
    let mut last = whole(path.at(0.0));
    dispatch.admit()?;
    send(POINTER_FLAG_DOWN | held, last).map_err(interrupted)?;
    let moves = (|| -> Result<()> {
        for point in path.points() {
            sleep(interval);
            dispatch.admit()?;
            send(POINTER_FLAG_UPDATE | held, whole(point)).map_err(interrupted)?;
            last = whole(point);
        }
        sleep(interval);
        Ok(())
    })();
    send(POINTER_FLAG_UP, last).map_err(interrupted)?;
    // An interruption after the press leaves a stroke cut short.
    moves.map_err(|error| match error.downcast::<Refusal>() {
        Ok(refusal) => refusal.into(),
        Err(error) => Refusal::uncertain(error.to_string()).into(),
    })
}

/// A **persistent** synthetic touch digitizer, created once and never
/// destroyed. This is load-bearing: a transient (per-stroke) device is gone
/// before WPF's WISP stylus stack can bind to it, so the OS falls back to
/// legacy touch→mouse promotion — which drags the user's cursor to the
/// contact. A *standing* digitizer is enumerated as a real tablet, so WPF (and
/// other stylus/pointer-aware frameworks) consume the contact as touch/stylus
/// and promote it to mouse INTERNALLY, without the OS moving the system cursor.
static TOUCH_DEV: Mutex<isize> = Mutex::new(0);

/// A stroke of the standing digitizer, one at a time across all sessions.
/// Unlike a pen (an absolute *cursor* device, which drags the user's pointer
/// along), a touch contact does not move the pointer.
fn touch_stroke(path: &DragPath, steps: usize) -> Result<()> {
    let mut standing = TOUCH_DEV.lock().unwrap_or_else(|e| e.into_inner());
    if *standing == 0 {
        *standing = device(PT_TOUCH)?.0 as isize;
    }
    let touch = HSYNTHETICPOINTERDEVICE(*standing as *mut c_void);
    // A window that is not pointer-aware still makes the OS promote the
    // primary contact to a mouse event, which drags the pointer to it, and
    // pinning or clipping the pointer drops the input. So the stroke is short,
    // since canvases only need the ends of the straight line, and the pointer
    // goes back where the user left it.
    let mut pointer = POINT::default();
    let known = unsafe { GetCursorPos(&mut pointer) }.is_ok();
    let send = |flags, at| unsafe {
        InjectSyntheticPointerInput(touch, &[packet(PT_TOUCH, false, flags, at)])
    };
    let steps = if path.waypoints().len() > 2 {
        steps.max(path.waypoints().len() - 1)
    } else {
        steps.clamp(1, 3)
    };
    let sent = stroke(send, path, steps, Duration::from_millis(2));
    if known {
        // The OS processes the promoted mouse messages slightly after the
        // injection, so a late move can overrun the first restore.
        unsafe {
            let _ = SetCursorPos(pointer.x, pointer.y);
            sleep(Duration::from_millis(12));
            let _ = SetCursorPos(pointer.x, pointer.y);
        }
    }
    sent
}

/// Drag along a path of screen points, for canvases whose content drops a
/// posted drag.
pub(crate) fn inject_drag(target: u64, path: &DragPath, drag: &Drag) -> Result<()> {
    // WPF's stylus stack only PROCESSES injected input while its window is the
    // active foreground one, which background delivery must not force.
    if super::delivery::is_wpf_target_window(target) {
        bail!(Refusal::background(
            "WPF reads an injected drag only while its window is in front"
        ));
    }
    let (x, y) = path.at(0.0);
    let behind = Behind::hold(target, (x.round() as i32, y.round() as i32), &drag.button)?;
    if !behind.barrel {
        return touch_stroke(path, drag.path.step_count());
    }
    let pen = Pen(device(PT_PEN)?);
    let send = |flags, at| unsafe {
        InjectSyntheticPointerInput(pen.0, &[packet(PT_PEN, true, flags, at)])
    };
    stroke(
        send,
        path,
        drag.path.step_count().max(8),
        Duration::from_millis(8),
    )
}

#[cfg(test)]
mod iconic_sentinel_tests {
    use super::*;

    /// The exact rect Win32 hands back for a minimized window, as documented on
    /// the capture-path guard in `capture.rs`.
    const ICONIC_RECT: (i32, i32, i32, i32) = (-32000, -32000, -31840, -31972);

    #[test]
    fn virtual_desktop_membership_has_no_magic_negative_ceiling() {
        assert!(point_in_rect(-31920, 50, -40000, 0, 50000, 2000));
    }

    #[test]
    fn iconic_center_is_outside_an_ordinary_virtual_desktop() {
        let (left, top, right, bottom) = ICONIC_RECT;
        let (cx, cy) = ((left + right) / 2, (top + bottom) / 2);
        assert!(!point_in_rect(cx, cy, -2560, -1080, 6400, 3240));
    }

    #[test]
    fn iconic_value_on_either_axis_is_outside_the_desktop() {
        assert!(!point_in_rect(640, -32000, -2560, -1080, 6400, 3240));
        assert!(!point_in_rect(-32000, 480, -2560, -1080, 6400, 3240));
    }

    #[test]
    fn real_negative_origin_monitor_points_remain_valid() {
        for (x, y) in [
            (-1920, 0),
            (-1795, 383),
            (-2560, 0),
            (0, -1080),
            (-1920, -1080),
            (0, 0),
            (1920, 1080),
        ] {
            assert!(point_in_rect(x, y, -2560, -1080, 6400, 3240));
        }
    }

    #[test]
    fn virtual_desktop_edges_and_invalid_extents_fail_closed() {
        assert!(point_in_rect(-1795, 383, -2560, -1080, 6400, 3240));
        assert!(!point_in_rect(-2561, 383, -2560, -1080, 6400, 3240));
        assert!(!point_in_rect(3840, 0, -2560, -1080, 6400, 3240));
        assert!(!point_in_rect(0, 0, 0, 0, 0, 1080));
        assert!(!point_in_rect(0, 0, 0, 0, 1920, -1));
    }
}

#[cfg(test)]
mod injection_point_tests {
    use super::screen_to_injection_point;

    #[test]
    fn primary_at_origin_is_unchanged() {
        assert_eq!(screen_to_injection_point(1000, 700, 0, 0), (1000, 700));
    }

    #[test]
    fn monitor_left_of_primary_shifts_by_its_width() {
        // Primary 3360x1440 at x 0, second monitor 1760x1440 at x -1760.
        assert_eq!(screen_to_injection_point(1000, 700, -1760, 0), (2760, 700));
        assert_eq!(screen_to_injection_point(-1000, 700, -1760, 0), (760, 700));
        assert_eq!(screen_to_injection_point(-1760, 0, -1760, 0), (0, 0));
    }

    #[test]
    fn monitor_above_primary_shifts_y() {
        assert_eq!(
            screen_to_injection_point(-5, -10, -1920, -1080),
            (1915, 1070)
        );
    }

    #[test]
    fn extreme_values_saturate() {
        assert_eq!(screen_to_injection_point(i32::MAX, 0, -1, 0), (i32::MAX, 0));
    }
}

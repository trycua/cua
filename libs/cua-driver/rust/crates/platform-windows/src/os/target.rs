// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What the pointer and keyboard adapters share: which window, control and
//! pixel a call names, whether they can take input, and where the agent cursor
//! is drawn.

use super::backend::{Native, ToolState};
use crate::uia::snapshot::RetainedElement;
use cua_driver_core::os_backend::{
    BadArgument, Disabled, InputFault, NoBackground, Refusal, Silent, Unreachable,
};
use cursor_overlay::{OverlayCommand, OVERLAY};
use std::time::Duration;

/// Pin the agent-cursor overlay above `hwnd` in the z-order, normalising to
/// the **root** ancestor so the pin lands on the window that actually appears
/// in the global z-stack.
///
/// For UWP / packaged apps the inner `Windows.UI.Core.CoreWindow` is hosted
/// inside `ApplicationFrameHost.exe` — UIA targets the inner window but only
/// the host appears in the z-order. `GA_ROOT` normalises both inputs to the
/// host so the overlay sits at z+1 of whatever is actually painted on screen.
///
/// No-op when the overlay is disabled or `key` is empty (a direct platform
/// call without lifecycle metadata).
pub(crate) fn pin_overlay_above(key: &str, hwnd: u64) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GA_ROOT};
    let root = unsafe { GetAncestor(HWND(hwnd as *mut _), GA_ROOT) };
    let wid = if !root.0.is_null() {
        root.0 as u64
    } else {
        hwnd
    };
    OVERLAY.send(key, OverlayCommand::PinAbove(wid));
}

/// Place and reveal a named session's cursor before keyboard or text input.
///
/// `explicit` is the targeted element's screen centre when the action has
/// one. Without it the cursor reuses its remembered position, then falls back
/// to the target window's centre, so the first keyboard action of a session
/// is visible, and last to the hardware pointer. Anonymous calls keep their
/// existing behavior. Geometry and overlay failures are observational and
/// never affect the input result.
pub(crate) async fn position_keyboard_cursor(
    state: &ToolState,
    call: &cua_driver_core::call::Call,
    hwnd: u64,
    explicit: Option<(f64, f64)>,
) {
    let Some(cursor_key) = call.named_cursor() else {
        return;
    };
    let remembered = state.cursor_registry.position(cursor_key);
    let (window_center, pointer) =
        if cursor_overlay::keyboard_cursor_target(explicit, remembered, None, None).is_none() {
            let center = (hwnd != 0).then(|| keyboard_window_center(hwnd)).flatten();
            (center, center.is_none().then(pointer_position).flatten())
        } else {
            (None, None)
        };
    let Some((x, y)) =
        cursor_overlay::keyboard_cursor_target(explicit, remembered, window_center, pointer)
    else {
        return;
    };
    if hwnd != 0 {
        pin_overlay_above(cursor_key, hwnd);
    }
    state.cursor_registry.aim(cursor_key, x, y);
}

fn pointer_position() -> Option<(f64, f64)> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point) }.ok()?;
    Some((f64::from(point.x), f64::from(point.y)))
}

fn keyboard_window_center(hwnd: u64) -> Option<(f64, f64)> {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
    let mut rect = RECT::default();
    unsafe { GetWindowRect(HWND(hwnd as *mut _), &mut rect) }.ok()?;
    (rect.right > rect.left && rect.bottom > rect.top).then(|| {
        (
            f64::from(rect.left + rect.right) / 2.0,
            f64::from(rect.top + rect.bottom) / 2.0,
        )
    })
}

/// Resolve the screen point a coordinate action should actuate at, scrolling
/// the target element into view first when its cached center lands off-screen.
///
/// The element cache captures each element's center at walk time. On a short
/// display a tall window reflows so some controls sit below the visible area;
/// their cached center then falls outside the window rect and a raw tap would
/// land on the taskbar / another window instead of the control. Before failing,
/// we ask the control to scroll itself visible via UIA
/// `ScrollItemPattern::ScrollIntoView` (the control drives its own
/// ScrollViewer), then re-read its *live* bounding-rect center.
///
/// Returns:
/// - `Ok((cx,cy))` unchanged when already in bounds — fast path, no COM call;
/// - `Ok((nx,ny))` with the post-scroll center when scrolling brought it in;
/// - `Err(refusal)` when minimized or still off-screen — a
///   clear error beats a misfire onto the taskbar.
///
/// Background-safe: ScrollIntoView is delivered over the accessibility channel
/// (wrapped in the UWP fg-steal bypass) and does not raise or activate the
/// window. MSAA-walked elements are skipped (no ScrollItemPattern) and keep the
/// existing failure.
pub(crate) fn resolve_onscreen_point_with_scroll(
    admitted: Option<&RetainedElement>,
    hwnd: u64,
    idx: usize,
    (cx, cy): (i32, i32),
    tool: &'static str,
    verb: &'static str,
) -> Result<(i32, i32), Refusal> {
    let out_of_view = || {
        unreachable(
            tool,
            Unreachable::OutOfView {
                index: idx,
                at: (cx, cy),
                verb,
            },
        )
    };
    // Issue #2015: refuse the iconic sentinel BEFORE the containment check
    // below, which structurally cannot catch it. A minimized window's
    // `GetWindowRect` is the off-screen iconic position
    // `(-32000, -32000)-(-31840, -31972)`, and UIA mirrors that same sentinel
    // into every element's `BoundingRectangle`. Both sides of
    // `point_in_window_bounds` are then poisoned identically, so a sentinel
    // center tests as *inside* its sentinel window rect, the guard passes, and
    // the click is posted to coordinates no monitor covers — the tool reports
    // success and nothing happens. `capture.rs` already refuses iconic windows
    // outright; the input path must refuse them too rather than silently no-op.
    refuse_minimized(hwnd, idx, tool, verb)?;
    let cached_center_in_window = crate::input::point_in_window_bounds(hwnd, cx, cy);
    if cached_center_in_window && !crate::input::point_on_virtual_desktop(cx, cy) {
        return Err(out_of_view());
    }
    // A center can still be clipped by a ScrollViewer or a docked sibling while
    // remaining inside the outer HWND rectangle. UIA's IsOffscreen property is
    // authoritative for that case; without it a foreground tap can land on the
    // visible control covering the stale point (for example a bottom toolbar).
    if let Some(retained) = admitted {
        // Geometry read while minimized is stale even when it happens to land
        // inside the restored window rect.
        let trust_cached = cached_center_in_window && !retained.read_while_minimized;
        if retained.is_uia() {
            let Ok(is_offscreen) =
                crate::uia::windows_enum::element_is_offscreen_bounded(hwnd, retained)
            else {
                let detail = format!("Element [{idx}] did not answer whether it is on screen");
                return Err(silent(tool, Silent::Read { detail }));
            };
            if trust_cached && is_offscreen != Some(true) {
                return Ok((cx, cy));
            }
            let scrolled = crate::uia::windows_enum::scroll_into_view_bounded(hwnd, retained);
            if let Some((nx, ny)) = scrolled_into_view(scrolled, idx, tool)? {
                if crate::input::point_in_window_bounds(hwnd, nx, ny) {
                    return Ok((nx, ny));
                }
            }
        } else if trust_cached {
            return Ok((cx, cy));
        }
        // `retained` drops here → COM Release.
    } else if cached_center_in_window {
        return Ok((cx, cy));
    }
    Err(out_of_view())
}

fn unreachable(tool: &'static str, why: Unreachable) -> Refusal {
    InputFault::Element { tool, why }.into()
}

pub(super) fn silent(tool: &'static str, why: Silent) -> Refusal {
    InputFault::Silent { tool, why }.into()
}

/// UIA IsOffscreen does not detect a sibling covering a native control.
/// Check after the cursor glide, immediately before a foreground gesture.
/// Semantic Invoke and windowless provider elements have no such hit test.
pub(super) fn refuse_covered_control(
    hwnd: u64,
    index: usize,
    admitted: Option<&RetainedElement>,
    (x, y): (i32, i32),
) -> Result<(), Refusal> {
    let control = admitted.and_then(RetainedElement::cached_native_window_handle);
    if control.is_none_or(|control| crate::input::mouse::hits_control(hwnd, control, x, y)) {
        return Ok(());
    }
    let why = Unreachable::OutOfView {
        index,
        at: (x, y),
        verb: "clicking",
    };
    Err(unreachable("click", why))
}

/// The control that takes a click at a screen point.
#[derive(Clone, Copy)]
pub(super) struct PixelTarget {
    pub at: (i32, i32),
    receiver: u64,
}

impl PixelTarget {
    /// A coordinate has no retained element. Bind it to the native recipient
    /// before gliding, so a new child window that appears during motion cannot
    /// silently receive the click. This does not identify windowless controls.
    pub(super) fn bind(pid: u32, hwnd: u64, at: (i32, i32)) -> Result<Self, Refusal> {
        let receiver = crate::input::mouse::child_at(hwnd, at.0, at.1);
        if !crate::input::mouse::ClickAnchor::matches(pid, hwnd, at, receiver) {
            refuse_blocked_window(pid, hwnd, None, "click")?;
            return Err(unreachable("click", Unreachable::PointChanged { at }));
        }
        Ok(Self { at, receiver })
    }

    /// The same control is still there, and its window takes input.
    pub(super) fn recheck(self, pid: u32, hwnd: u64) -> Result<(), Refusal> {
        refuse_blocked_window(pid, hwnd, None, "click")?;
        let Self { at, receiver } = self;
        if crate::input::mouse::child_at(hwnd, at.0, at.1) != receiver {
            return Err(unreachable("click", Unreachable::PointChanged { at }));
        }
        Ok(())
    }
}

/// The new center of an element that was asked to scroll itself into view.
pub(super) fn scrolled_into_view(
    scrolled: Result<Option<(i32, i32)>, ()>,
    index: usize,
    tool: &'static str,
) -> Result<Option<(i32, i32)>, Refusal> {
    scrolled.map_err(|()| silent(tool, Silent::ScrollIntoView { index }))
}

pub(super) async fn refuse_if_window_unanswered(
    hwnd: u64,
    tool: &'static str,
) -> Result<(), Refusal> {
    use crate::input::keyboard::{post_target_answers, POST_TARGET_ANSWER_MS};
    let answers = tokio::task::spawn_blocking(move || post_target_answers(hwnd))
        .await
        .map_err(Refusal::task)??;
    if answers {
        return Ok(());
    }
    let within = Duration::from_millis(POST_TARGET_ANSWER_MS.into());
    let why = Silent::Window {
        window: hwnd,
        within,
    };
    Err(silent(tool, why))
}

/// Re-read `IsEnabled` on an admitted token target and refuse a disabled one
/// before any cursor or input work, as macOS does (`element_disabled`). The
/// snapshot's `enabled` can be stale. An element whose state cannot be read
/// is left to the tool; one whose app does not answer in time is refused.
pub(super) async fn refuse_if_disabled(
    pid: u32,
    window: Option<u64>,
    admitted: Option<&RetainedElement>,
    tool: &'static str,
) -> Result<(), Refusal> {
    let read = read_is_enabled(pid, admitted).await;
    refuse_enabled_read(read, true, (pid, window), tool)
}

pub(super) async fn refuse_if_unanswered(
    pid: u32,
    window: Option<u64>,
    admitted: Option<&RetainedElement>,
    tool: &'static str,
) -> Result<(), Refusal> {
    let read = read_is_enabled(pid, admitted).await;
    refuse_enabled_read(read, false, (pid, window), tool)
}

async fn read_is_enabled(pid: u32, admitted: Option<&RetainedElement>) -> Result<Option<bool>, ()> {
    let Some(element) = admitted.cloned() else {
        return Ok(None);
    };
    tokio::task::spawn_blocking(move || {
        crate::uia::windows_enum::element_is_enabled_bounded(pid, &element)
    })
    .await
    .unwrap_or(Ok(None))
}

pub(super) fn refuse_enabled_read(
    read: Result<Option<bool>, ()>,
    refuse_disabled: bool,
    target: (u32, Option<u64>),
    tool: &'static str,
) -> Result<(), Refusal> {
    match read {
        Err(()) => Err(silent(tool, Silent::Enabled)),
        Ok(Some(false)) if refuse_disabled => Err(disabled(target, tool)),
        Ok(_) => Ok(()),
    }
}

/// Wait only for a pending Task View registration, before dispatching any
/// input. The caller still owns the guard across the whole background action.
pub(super) async fn background_guard(
    window: Option<u64>,
    protect: bool,
) -> Result<Option<crate::input::NoActivateGuard>, Refusal> {
    let Some(window) = window.filter(|_| protect) else {
        return Ok(None);
    };
    crate::input::NoActivateGuard::for_action(window)
        .await
        .map(Some)
        .map_err(|cause| {
            NoBackground::ActivationGuard {
                cause: cause.to_string(),
            }
            .into()
        })
}

/// The app can disable the owner during a cursor glide. UIA may still
/// report its child enabled, and a window message can still mutate it.
/// An admitted native control on an enabled owned dialog remains valid.
pub(super) fn refuse_blocked_window(
    pid: u32,
    hwnd: u64,
    admitted: Option<&RetainedElement>,
    tool: &'static str,
) -> Result<(), Refusal> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
    if unsafe { IsWindowEnabled(HWND(hwnd as *mut _)) }.as_bool() {
        return Ok(());
    }
    let control = admitted.and_then(|e| e.cached_native_window_handle());
    if control.is_some_and(|h| crate::win32::windows::in_enabled_owned_dialog(pid, hwnd, h)) {
        return Ok(());
    }
    Err(disabled((pid, Some(hwnd)), tool))
}

fn disabled((pid, window): (u32, Option<u64>), tool: &'static str) -> Refusal {
    let why = Disabled::ElementOrWindow;
    InputFault::Disabled {
        tool,
        pid,
        window,
        why,
    }
    .into()
}

/// A minimized window's elements all report the iconic position, which no
/// display covers.
pub(super) fn refuse_minimized(
    hwnd: u64,
    index: usize,
    tool: &'static str,
    verb: &'static str,
) -> Result<(), Refusal> {
    if crate::input::window_is_iconic(hwnd) {
        return Err(unreachable(
            tool,
            Unreachable::WindowMinimized { index, verb },
        ));
    }
    Ok(())
}

/// Convert (px, py) — "window-local screenshot pixels, top-left origin
/// of the PNG returned by `get_window_state`" — to screen coordinates.
///
/// The capture path (`crate::capture::screenshot_window`) takes the
/// PrintWindow buffer (sized to `GetWindowRect`) and crops it to
/// `DWMWA_EXTENDED_FRAME_BOUNDS` with a 1-pixel inset on each side
/// (`DWM_CROP_INSET_PX`). So the bitmap's top-left in screen coords is
/// `(dwm_frame.left + 1, dwm_frame.top + 1)` — and CALLER coordinates
/// `(px, py)` are offsets relative to that origin.
///
/// Pre-PR-#1697 the click / right_click / double_click / drag impls
/// called `ClientToScreen(px, py)`, which interprets the offsets as
/// CLIENT-area relative — so the screen click landed ~30 px BELOW the
/// bitmap location the agent intended (the title-bar height got added).
/// This helper aligns the screen mapping with what the screenshot
/// actually shows.
///
/// Fallbacks: if the DWM call fails (very old Windows / shell-extension
/// hook) we degrade to `GetWindowRect.top-left + (px, py)` — matches
/// the capture fallback which also keeps the full PrintWindow bitmap
/// without crop.
pub(crate) fn bitmap_to_screen(hwnd: u64, px: i32, py: i32) -> (i32, i32) {
    let (left, top) = crate::capture::window_capture_origin(hwnd).unwrap_or((0, 0));
    (left + px, top + py)
}

impl Native {
    /// Button presses and overlay-only hovers share the capture bitmap frame.
    pub(super) fn window_point(
        &self,
        call: &cua_driver_core::call::Call,
        pid: u32,
        hwnd: u64,
        point: (f64, f64),
    ) -> Result<(i32, i32), Refusal> {
        let (x, y) = self.bitmap_point(call, pid, hwnd, point)?;
        Ok(bitmap_to_screen(hwnd, x, y))
    }

    /// A pixel of the caller's screenshot in the native window bitmap.
    pub(super) fn bitmap_point(
        &self,
        call: &cua_driver_core::call::Call,
        pid: u32,
        hwnd: u64,
        (x, y): (f64, f64),
    ) -> Result<(i32, i32), Refusal> {
        let ratio = self.screenshot_scale(call, pid, Some(hwnd))?;
        Ok(((x * ratio) as i32, (y * ratio) as i32))
    }

    pub(super) fn screenshot_scale(
        &self,
        call: &cua_driver_core::call::Call,
        pid: u32,
        window: Option<u64>,
    ) -> Result<f64, Refusal> {
        let snapshots = &self.state.snapshots;
        Ok(snapshots.screenshot_scale(pid as i32, window, call)?)
    }
}

/// The cursor this call moves. A call without a lifecycle session has none.
pub(crate) fn resolve_cursor_key(call: &cua_driver_core::call::Call) -> String {
    call.cursor_key(cua_driver_contract::Platform::Windows)
}

pub(super) fn cursor_controls(state: &ToolState) -> cursor_overlay::tools::SessionCursors {
    cursor_overlay::tools::SessionCursors {
        disabled: (!state.cursor_overlay_enabled)
            .then_some(cua_driver_core::agent_cursor::OverlayUnavailableReason::NotEnabledByHost),
        platform: cua_driver_contract::Platform::Windows,
        registry: state.cursor_registry.clone(),
    }
}

/// Whether `target` is the admitted window `owner` or one of its children,
/// owned by `pid`.
pub(super) fn native_target_in_window(target: u64, owner: u64, pid: u32) -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsChild};

    let native = HWND(target as *mut _);
    let mut target_pid = 0;
    let thread = unsafe { GetWindowThreadProcessId(native, Some(&mut target_pid)) };
    thread != 0
        && target_pid == pid
        && (target == owner || unsafe { IsChild(HWND(owner as *mut _), native).as_bool() })
}

/// Whether a background element key belongs to an embedded WebView rather
/// than a native control beside it. `native` is the element's nearest HWND:
/// its own, or a windowless element's nearest windowed ancestor. Only an HWND
/// inside a Chromium window proves WebView content; anything else, including
/// no HWND at all, keeps the exact-HWND route, which refuses what it cannot
/// address instead of focus-clicking a native control.
pub(super) fn element_in_embedded_webview(
    native: Option<u64>,
    owner: u64,
    is_chromium: impl Fn(u64) -> bool,
    parent: impl Fn(u64) -> u64,
) -> bool {
    let Some(mut current) = native else {
        return false;
    };
    for _ in 0..64 {
        if current == 0 {
            return false;
        }
        if is_chromium(current) {
            return true;
        }
        if current == owner {
            return false;
        }
        current = parent(current);
    }
    false
}

pub(super) fn native_parent(hwnd: u64) -> u64 {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GA_PARENT};
    unsafe { GetAncestor(HWND(hwnd as *mut _), GA_PARENT) }.0 as usize as u64
}

/// The window a call names, or the front one of its process.
pub(crate) async fn input_window(pid: u32, hwnd_opt: Option<u64>) -> Result<u64, Refusal> {
    if let Some(hwnd) = hwnd_opt {
        return Ok(hwnd);
    }
    cua_driver_core::desktop_state::spawn_blocking(move || crate::win32::list_windows(Some(pid)))
        .await
        .unwrap_or_default()
        .first()
        .map(|w| w.hwnd)
        .ok_or_else(|| BadArgument::NoWindow { pid }.into())
}

fn wait_for_cached_element_keyboard_focus(
    admitted: Option<&RetainedElement>,
    timeout: std::time::Duration,
) -> bool {
    let ms = std::time::Duration::from_millis;
    let deadline = std::time::Instant::now() + timeout;
    let focused = || {
        let element = admitted?;
        element.element_has_keyboard_focus()?.then_some(())
    };
    cua_driver_core::desktop_state::desktop()
        .await_fact(deadline, ms(10), ms(50), focused)
        .is_some()
}

/// Establish exact UIA child focus after the owning top-level HWND is already
/// confirmed foreground. Chromium providers sometimes reject UIA `SetFocus`;
/// in that case a real click at the accessibility-derived center is the
/// bounded fallback. Both routes require `CurrentHasKeyboardFocus` read-back
/// before any keyboard input is allowed to leave the driver.
///
/// An element that already reports keyboard focus is left alone: in
/// Chromium/CEF apps a repeated `SetFocus` on the focused control is not a
/// no-op and can collapse transient UI such as an expanding search box
/// (#8722). `false` or an unreadable focus state keeps the `SetFocus` path.
pub(crate) fn focus_cached_element_for_foreground(
    admitted: Option<&RetainedElement>,
    hwnd: u64,
    element_index: usize,
    click_point: Option<(i32, i32)>,
) -> anyhow::Result<()> {
    // `fg_bypass` is a background-only shield: for Chromium it disables the
    // top-level HWND while UIA runs so the provider cannot self-activate. A
    // disabled foreground window immediately loses foreground on Windows,
    // which would make the enclosing verify-before-SendInput transaction
    // fail closed. The foreground route has already activated the exact HWND,
    // so focus the cached element directly and verify it below.
    focus_element_for_foreground_with(
        || admitted.and_then(RetainedElement::element_has_keyboard_focus),
        || {
            admitted
                .ok_or_else(|| anyhow::anyhow!("missing admitted element"))
                .and_then(|element| element.focus_element())
        },
        |timeout| wait_for_cached_element_keyboard_focus(admitted, timeout),
        click_point.map(|(x, y)| {
            move || crate::input::send_click_synthesized_active_mods(hwnd, x, y, 1, "left", &[])
        }),
        hwnd,
        element_index,
    )
}

/// The focus decision behind [`focus_cached_element_for_foreground`], with
/// the UIA read-back, `SetFocus`, focus wait, and fallback click passed in.
fn focus_element_for_foreground_with<Click>(
    has_keyboard_focus: impl FnOnce() -> Option<bool>,
    set_focus: impl FnOnce() -> anyhow::Result<()>,
    wait_for_focus: impl Fn(std::time::Duration) -> bool,
    click: Option<Click>,
    hwnd: u64,
    element_index: usize,
) -> anyhow::Result<()>
where
    Click: FnOnce() -> anyhow::Result<()>,
{
    if has_keyboard_focus() == Some(true) {
        return Ok(());
    }

    let set_focus = set_focus();
    // the idle clock pauses while this worker is busy. The 2 s borrow cap
    // still bounds this wait and the fallback click.
    if set_focus.is_ok() && wait_for_focus(std::time::Duration::from_millis(180)) {
        return Ok(());
    }

    if let Some(click) = click {
        click()?;
        if wait_for_focus(std::time::Duration::from_millis(500)) {
            return Ok(());
        }
    }

    let detail = set_focus
        .err()
        .map(|error| format!("; UIA SetFocus failed: {error}"))
        .unwrap_or_default();
    crate::foreground_error::refuse_foreground!(
        "Windows did not confirm keyboard focus on exact UIA element \
         [{element_index}] in HWND 0x{hwnd:x}{detail}; no keyboard input was sent"
    )
}

#[cfg(test)]
mod is_enabled_refusal_tests {
    use super::{refuse_enabled_read, scrolled_into_view, Refusal};
    use cua_driver_core::observations::SnapshotPayload;

    fn code<T>(result: Result<T, Refusal>) -> Option<String> {
        result.err().and_then(|refusal| refusal.code())
    }

    #[test]
    fn the_element_tools_refuse_an_unanswered_read_and_only_some_refuse_a_disabled_one() {
        let refused = |read, refuse_disabled| {
            code(refuse_enabled_read(
                read,
                refuse_disabled,
                (1, None),
                "click",
            ))
        };
        for refuse_disabled in [true, false] {
            assert_eq!(
                refused(Err(()), refuse_disabled).as_deref(),
                Some("app_unresponsive")
            );
            assert_eq!(refused(Ok(None), refuse_disabled), None);
            assert_eq!(refused(Ok(Some(true)), refuse_disabled), None);
        }
        assert_eq!(
            refused(Ok(Some(false)), true).as_deref(),
            Some("element_disabled")
        );
        assert_eq!(refused(Ok(Some(false)), false), None);
    }

    #[test]
    fn only_an_unanswered_scroll_into_view_refuses_with_app_unresponsive() {
        let refused = |scrolled| code(scrolled_into_view(scrolled, 3, "click"));
        assert_eq!(refused(Err(())).as_deref(), Some("app_unresponsive"));
        assert_eq!(refused(Ok(None)), None);
        assert_eq!(refused(Ok(Some((1, 2)))), None);
    }

    #[tokio::test]
    #[ignore = "needs a live UIA root (interactive desktop); drives the per-process gate"]
    async fn a_busy_is_enabled_read_refuses_before_any_input() {
        let pid = u32::MAX - 4;
        let element = super::super::backend::live_uia_root_snapshot().retain(0);
        assert!(element.is_some());

        let release = crate::uia::windows_enum::hold_process_gate(pid);
        let refusal = super::refuse_if_disabled(pid, None, element.as_ref(), "click").await;
        release.send(()).unwrap();
        assert_eq!(
            code(refusal).as_deref(),
            Some("app_unresponsive"),
            "a busy IsEnabled read refuses the action"
        );
    }
}

#[cfg(test)]
mod embedded_webview_tests {
    use super::element_in_embedded_webview;

    const OWNER: u64 = 0x100;
    const EDIT: u64 = 0x200;
    const WEBVIEW_HOST: u64 = 0x300;
    const RENDERER: u64 = 0x400;

    fn is_chromium(hwnd: u64) -> bool {
        hwnd == WEBVIEW_HOST
    }

    fn parent(hwnd: u64) -> u64 {
        match hwnd {
            EDIT | WEBVIEW_HOST => OWNER,
            RENDERER => WEBVIEW_HOST,
            _ => 0,
        }
    }

    #[test]
    fn native_control_beside_a_webview_keeps_its_exact_hwnd() {
        assert!(!element_in_embedded_webview(
            Some(EDIT),
            OWNER,
            is_chromium,
            parent
        ));
        // A windowless native control's nearest HWND is the owner itself.
        assert!(!element_in_embedded_webview(
            Some(OWNER),
            OWNER,
            is_chromium,
            parent
        ));
    }

    #[test]
    fn element_without_a_windowed_ancestor_is_not_webview_content() {
        assert!(!element_in_embedded_webview(
            None,
            OWNER,
            is_chromium,
            parent
        ));
    }

    #[test]
    fn webview_elements_take_the_focus_click_route() {
        assert!(element_in_embedded_webview(
            Some(OWNER),
            OWNER,
            |hwnd| hwnd == OWNER,
            parent
        ));
        assert!(element_in_embedded_webview(
            Some(WEBVIEW_HOST),
            OWNER,
            is_chromium,
            parent
        ));
        assert!(element_in_embedded_webview(
            Some(RENDERER),
            OWNER,
            is_chromium,
            parent
        ));
    }
}

#[cfg(test)]
mod foreground_element_focus_tests {
    use super::focus_element_for_foreground_with;
    use std::cell::Cell;

    type Click = fn() -> anyhow::Result<()>;

    /// #8722: an element that already has keyboard focus must not be
    /// re-focused, because Chromium/CEF treats the repeated `SetFocus` as a
    /// real focus change and collapses transient UI.
    #[test]
    fn already_focused_element_is_not_refocused() {
        let set_focus_calls = Cell::new(0);
        let result = focus_element_for_foreground_with(
            || Some(true),
            || {
                set_focus_calls.set(set_focus_calls.get() + 1);
                Ok(())
            },
            |_| panic!("an already focused element needs no focus wait"),
            Some(|| -> anyhow::Result<()> {
                panic!("an already focused element must not be clicked")
            }),
            0x10,
            3,
        );
        assert!(result.is_ok());
        assert_eq!(set_focus_calls.get(), 0);
    }

    #[test]
    fn unfocused_or_unknown_element_still_gets_set_focus() {
        for focused in [Some(false), None] {
            let set_focus_calls = Cell::new(0);
            let result = focus_element_for_foreground_with(
                || focused,
                || {
                    set_focus_calls.set(set_focus_calls.get() + 1);
                    Ok(())
                },
                |_| true,
                None::<Click>,
                0x10,
                3,
            );
            assert!(result.is_ok(), "{focused:?}");
            assert_eq!(set_focus_calls.get(), 1, "{focused:?}");
        }
    }

    #[test]
    fn unconfirmed_focus_refuses_with_foreground_unavailable() {
        let clicks = Cell::new(0);
        let error = focus_element_for_foreground_with(
            || Some(false),
            || anyhow::bail!("provider refused"),
            |_| false,
            Some(|| -> anyhow::Result<()> {
                clicks.set(clicks.get() + 1);
                Ok(())
            }),
            0x10,
            3,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(clicks.get(), 1);
        assert_eq!(
            error,
            "foreground_unavailable: Windows did not confirm keyboard focus on exact UIA \
             element [3] in HWND 0x10; UIA SetFocus failed: provider refused; no keyboard \
             input was sent"
        );
    }
}

#[cfg(test)]
mod modal_glide_tests {
    use super::{refuse_blocked_window, PixelTarget};
    use windows::core::w;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WINDOW_STYLE, WS_CHILD, WS_POPUP,
        WS_VISIBLE,
    };

    // Keep the top-level windows hidden. No focus change or input is required.
    fn window(parent: Option<HWND>, style: WINDOW_STYLE, size: i32) -> HWND {
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                style,
                0,
                0,
                size,
                size,
                parent,
                None,
                None,
                None,
            )
            .unwrap()
        }
    }

    #[tokio::test]
    async fn window_hover_uses_the_same_bitmap_origin_as_a_click() {
        use cua_driver_core::tool::Tool;
        use windows::Win32::UI::WindowsAndMessaging::MoveWindow;
        let window = window(None, WS_POPUP, 100);
        unsafe { MoveWindow(window, 120, 80, 100, 100, false).unwrap() };
        let hwnd = window.0 as u64;
        let expected = super::bitmap_to_screen(hwnd, 12, 15);
        let native = super::Native::for_test();
        let result = native
            .tool(cua_driver_core::os_backend::Operation::Hover)
            .invoke(serde_json::json!({
                "pid":std::process::id(), "window_id":hwnd, "session":"hover-test",
                "x":12, "y":15, "_native_window_pixels":true
            }))
            .await;
        unsafe { DestroyWindow(window).unwrap() };
        assert_ne!(expected, (12, 15));
        assert_ne!(result.is_error, Some(true));
        assert_eq!(
            native.state.cursor_registry.position("hover-test"),
            Some((f64::from(expected.0), f64::from(expected.1)))
        );
    }

    #[test]
    fn a_new_child_at_the_click_point_refuses_only_the_covered_point() {
        let parent = window(None, WS_POPUP, 100);
        let hwnd = parent.0 as u64;
        let pid = std::process::id();
        let covered = PixelTarget::bind(pid, hwnd, (5, 5)).unwrap();
        let clear = PixelTarget::bind(pid, hwnd, (50, 50)).unwrap();
        assert_eq!(covered.receiver, hwnd);
        assert!(covered.recheck(pid, hwnd).is_ok());
        let child = window(Some(parent), WS_CHILD | WS_VISIBLE, 30);
        let refusal = covered.recheck(pid, hwnd).unwrap_err();
        assert_eq!(refusal.code().as_deref(), Some("element_not_visible"));
        assert!(clear.recheck(pid, hwnd).is_ok());
        unsafe { DestroyWindow(child) }.unwrap();
        assert!(covered.recheck(pid, hwnd).is_ok());
        unsafe { DestroyWindow(parent) }.unwrap();
    }

    #[tokio::test]
    async fn a_planned_point_cannot_follow_a_replacement_before_the_glide() {
        use crate::input::mouse::ClickAnchor;
        let parent = window(None, WS_POPUP, 100);
        let hwnd = parent.0 as u64;
        let pid = std::process::id();
        let bounds = cua_driver_contract::WindowBounds {
            x: -2.0,
            y: -2.0,
            width: 150.0,
            height: 150.0,
        };
        let bind = |pid| ClickAnchor::bind(pid, hwnd, &bounds, 100, [5, 5]);
        assert_eq!(
            bind(pid + 1).err().unwrap().to_string(),
            "click target window changed"
        );
        let anchor = bind(pid).unwrap();
        let check = || async { PixelTarget::bind(pid, hwnd, (5, 5)) };
        assert!(ClickAnchor::scope(Some(anchor), check()).await.is_ok());
        let child = window(Some(parent), WS_CHILD | WS_VISIBLE, 30);
        let refused = ClickAnchor::scope(Some(anchor), check()).await;
        let refusal = refused.err().unwrap();
        assert_eq!(refusal.code().as_deref(), Some("element_not_visible"));
        // A subsequent dispatch is independent of the earlier plan.
        assert!(check().await.is_ok());
        unsafe { DestroyWindow(child) }.unwrap();
        unsafe { DestroyWindow(parent) }.unwrap();
    }

    #[test]
    fn disabling_the_owner_during_motion_refuses_only_the_owner() {
        unsafe {
            let owner = window(None, WS_POPUP, 10);
            let dialog = window(Some(owner), WS_POPUP, 10);
            let pid = std::process::id();
            let check = |window| refuse_blocked_window(pid, window, None, "click");
            assert!(check(owner.0 as u64).is_ok());
            let _ = EnableWindow(owner, false);
            let refusal = check(owner.0 as u64).unwrap_err();
            assert_eq!(refusal.code().as_deref(), Some("element_disabled"));
            assert!(check(dialog.0 as u64).is_ok());
            let _ = EnableWindow(owner, true);
            assert!(check(owner.0 as u64).is_ok());
            DestroyWindow(owner).unwrap();
        }
    }
}

#[cfg(test)]
mod unanswered_window_tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};

    use cua_driver_core::{protocol::ToolResult, tool::Tool};
    use serde_json::{json, Value};
    use windows::core::w;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, PeekMessageW, MSG, PM_REMOVE,
        WINDOW_EX_STYLE, WM_CHAR, WM_KEYDOWN, WM_SYSKEYDOWN, WS_POPUP,
    };

    use super::Native;

    const HANG: Duration = Duration::from_secs(10);

    async fn timed(tool: &dyn Tool, args: Value) -> (ToolResult, Duration) {
        let started = Instant::now();
        let result = tool.invoke(args).await;
        (result, started.elapsed())
    }

    fn wait_until(deadline: Duration, done: impl Fn() -> bool) {
        let started = Instant::now();
        while !done() && started.elapsed() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[tokio::test]
    async fn a_hung_window_target_refuses_every_posted_key_route_and_receives_nothing() {
        let keys = Arc::new(AtomicUsize::new(0));
        let awake = Arc::new(AtomicBool::new(false));
        let (hwnd_tx, hwnd_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let target = std::thread::spawn({
            let (keys, awake) = (keys.clone(), awake.clone());
            move || unsafe {
                let instance = GetModuleHandleW(None).expect("module handle");
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("STATIC"),
                    w!(""),
                    WS_POPUP,
                    0,
                    0,
                    10,
                    10,
                    None,
                    None,
                    Some(instance.into()),
                    None,
                )
                .expect("create popup");
                hwnd_tx.send(hwnd.0 as usize as u64).expect("send hwnd");
                std::thread::sleep(HANG);
                while matches!(stop_rx.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        if matches!(msg.message, WM_KEYDOWN | WM_SYSKEYDOWN | WM_CHAR) {
                            keys.fetch_add(1, Ordering::SeqCst);
                        }
                        DispatchMessageW(&msg);
                    }
                    awake.store(true, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(5));
                }
                let _ = DestroyWindow(hwnd);
            }
        });
        let hwnd = hwnd_rx.recv().expect("target hwnd");
        let native = Native::for_test();
        let pid = std::process::id();

        let hung = [
            timed(
                &native.tool(cua_driver_core::os_backend::Operation::PressKey),
                json!({ "pid": pid, "window_id": hwnd, "key": "a" }),
            )
            .await,
            timed(
                &native.tool(cua_driver_core::os_backend::Operation::PressKey),
                json!({ "pid": pid, "window_id": hwnd, "key": "f5" }),
            )
            .await,
            timed(
                &native.tool(cua_driver_core::os_backend::Operation::TypeText),
                json!({ "pid": pid, "window_id": hwnd, "text": "hi" }),
            )
            .await,
        ];
        wait_until(HANG * 2, || awake.load(Ordering::SeqCst));
        let received_while_hung = keys.load(Ordering::SeqCst);
        let (answered, _) = timed(
            &native.tool(cua_driver_core::os_backend::Operation::PressKey),
            json!({ "pid": pid, "window_id": hwnd, "key": "a" }),
        )
        .await;
        wait_until(Duration::from_secs(2), || keys.load(Ordering::SeqCst) > 0);
        let received_after_wake = keys.load(Ordering::SeqCst);
        let _ = stop_tx.send(());
        target.join().expect("target thread");

        for (result, elapsed) in &hung {
            let structured = result.structured_content.as_ref().expect("refusal");
            assert_eq!(structured["code"], "app_unresponsive", "{result:?}");
            assert_eq!(structured["effect"], "refused", "{result:?}");
            assert!(
                elapsed < &Duration::from_secs(3),
                "refused after {elapsed:?}"
            );
        }
        assert_eq!(received_while_hung, 0, "a refused call posted input");
        assert_ne!(answered.is_error, Some(true), "{answered:?}");
        assert_eq!(received_after_wake, 1, "the awake target got one key");
    }

    #[tokio::test]
    async fn a_destroyed_window_target_is_not_refused_as_unresponsive() {
        let hwnd = unsafe {
            let instance = GetModuleHandleW(None).expect("module handle");
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                10,
                10,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .expect("create popup");
            DestroyWindow(hwnd).expect("destroy popup");
            hwnd.0 as usize as u64
        };
        let native = Native::for_test();
        let pid = std::process::id();

        for (result, _) in [
            timed(
                &native.tool(cua_driver_core::os_backend::Operation::PressKey),
                json!({ "pid": pid, "window_id": hwnd, "key": "a" }),
            )
            .await,
            timed(
                &native.tool(cua_driver_core::os_backend::Operation::PressKey),
                json!({ "pid": pid, "window_id": hwnd, "key": "f5" }),
            )
            .await,
            timed(
                &native.tool(cua_driver_core::os_backend::Operation::TypeText),
                json!({ "pid": pid, "window_id": hwnd, "text": "hi" }),
            )
            .await,
        ] {
            let expected = windows::core::Error::from_hresult(windows::core::HRESULT::from_win32(
                windows::Win32::Foundation::ERROR_INVALID_WINDOW_HANDLE.0,
            ));
            assert_eq!(result.is_error, Some(true), "{result:?}");
            assert!(
                matches!(
                    result.content.as_slice(),
                    [cua_driver_core::protocol::Content::Text { text, .. }] if text == &expected.to_string()
                ),
                "{result:?}"
            );
        }
    }
}

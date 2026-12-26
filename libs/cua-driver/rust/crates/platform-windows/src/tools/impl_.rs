// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Real Windows tool implementations (compiled only on Windows).

use async_trait::async_trait;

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
/// call without lifecycle metadata); the render thread drops the command.
pub(crate) fn pin_overlay_above(key: &str, hwnd: u64) {
    if key.is_empty() {
        return;
    }
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GA_ROOT};
    let root = unsafe { GetAncestor(HWND(hwnd as *mut _), GA_ROOT) };
    let wid = if !root.0.is_null() {
        root.0 as u64
    } else {
        hwnd
    };
    crate::overlay::send_command(
        key.to_owned(),
        cursor_overlay::OverlayCommand::PinAbove(wid),
    );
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
    let remembered = state
        .cursor_registry
        .get(cursor_key)
        .and_then(|cursor| cursor.x.zip(cursor.y));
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
    overlay_glide_to(cursor_key, x, y, None);
    state.cursor_registry.remember_position(cursor_key, x, y);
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
/// - `Err(result)` with a typed refusal when minimized or still off-screen — a
///   clear error beats a misfire onto the taskbar.
///
/// Background-safe: ScrollIntoView is delivered over the accessibility channel
/// (wrapped in the UWP fg-steal bypass) and does not raise or activate the
/// window. MSAA-walked elements are skipped (no ScrollItemPattern) and keep the
/// existing failure.
pub(crate) fn resolve_onscreen_point_with_scroll(
    admitted: &Option<crate::uia::snapshot::RetainedElement>,
    hwnd: u64,
    idx: usize,
    cx: i32,
    cy: i32,
    action_verb: &str,
) -> Result<(i32, i32), ToolResult> {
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
    if let Some(refusal) = minimized_element_refusal(hwnd, idx, cx, cy, action_verb) {
        return Err(refusal);
    }
    let cached_center_in_window = crate::input::point_in_window_bounds(hwnd, cx, cy);
    if cached_center_in_window && !crate::input::point_on_virtual_desktop(cx, cy) {
        let message = format!(
            "Element [{idx}] resolves to ({cx},{cy}) inside window 0x{hwnd:x}, but \
             that point is outside the live Windows virtual desktop. The bounds \
             may be a stale iconic position, so {action_verb} was refused before \
             input dispatch. Restore or move the window onto a display, then \
             re-snapshot with get_window_state before retrying."
        );
        return Err(element_not_visible(message));
    }
    // A center can still be clipped by a ScrollViewer or a docked sibling while
    // remaining inside the outer HWND rectangle. UIA's IsOffscreen property is
    // authoritative for that case; without it a foreground tap can land on the
    // visible control covering the stale point (for example a bottom toolbar).
    if let Some(retained) = admitted.as_ref() {
        // Geometry read while minimized is stale even when it happens to land
        // inside the restored window rect.
        let trust_cached = cached_center_in_window && !retained.read_while_minimized;
        if retained.is_uia() {
            let Ok(is_offscreen) =
                crate::uia::windows_enum::element_is_offscreen_bounded(hwnd, retained)
            else {
                return Err(app_unresponsive_refusal(format!(
                    "Element [{idx}] did not answer whether it is on screen (its app took over \
                     2 s, or has not returned an earlier UI Automation call), so {action_verb} \
                     was refused before any input. Retry once the app responds."
                )));
            };
            if trust_cached && is_offscreen != Some(true) {
                return Ok((cx, cy));
            }
            let scrolled = crate::uia::windows_enum::scroll_into_view_bounded(hwnd, retained);
            if let Some(refusal) = unanswered_scroll_refusal(&scrolled, idx, action_verb) {
                return Err(refusal);
            }
            if let Ok(Some((nx, ny))) = scrolled {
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
    let message = format!(
        "Element [{idx}] resolves to ({cx},{cy}) but is not visibly actionable — \
         tried UIA ScrollIntoView but it is still off-screen, so {action_verb} \
         would land on whatever covers that point. Make the window taller or \
         scroll the region into view, then retry."
    );
    Err(element_not_visible(message))
}

pub(super) fn element_not_visible(message: String) -> ToolResult {
    ToolResult::error(message.clone()).with_structured(json!({
        "status": "refused",
        "code": "element_not_visible",
        "effect": "refused",
        "refusal": {
            "code": "element_not_visible",
            "message": message,
        }
    }))
}

/// UIA IsOffscreen does not detect a sibling covering a native control.
/// Check after the cursor glide, immediately before a foreground gesture.
/// Semantic Invoke and windowless provider elements have no such hit test.
pub(super) fn refuse_covered_control(
    hwnd: u64,
    idx: usize,
    admitted: Option<&crate::uia::snapshot::RetainedElement>,
    x: i32,
    y: i32,
) -> Option<ToolResult> {
    let control = admitted?.cached_native_window_handle()?;
    (!crate::input::mouse::hits_control(hwnd, control, x, y)).then(|| {
        element_not_visible(format!(
            "Element [{idx}] moved or is covered at ({x},{y}). No click was sent. \
             Check the new view for an obstruction before retrying."
        ))
    })
}

/// A coordinate has no retained element. Bind it to the native recipient
/// before gliding, so a new child window that appears during motion cannot
/// silently receive the click. This does not identify windowless controls.
pub(super) async fn prepare_pixel_click(
    pid: u32,
    hwnd: u64,
    key: &str,
    (x, y): (i32, i32),
    tool: &str,
) -> Option<ToolResult> {
    let before = crate::input::mouse::child_at(hwnd, x, y);
    if !crate::input::mouse::ClickAnchor::matches(pid, hwnd, (x, y), before) {
        return refuse_blocked_window(pid, hwnd, None, tool).or_else(|| {
            Some(element_not_visible(format!(
                "The control at ({x},{y}) changed since this plan began. No click was sent. \
                 Check the new view before retrying."
            )))
        });
    }
    pin_overlay_above(key, hwnd);
    overlay_glide_to(key, f64::from(x), f64::from(y), None);
    refuse_blocked_window(pid, hwnd, None, tool)
        .or_else(|| refuse_changed_pixel_target(hwnd, x, y, before))
}

fn refuse_changed_pixel_target(hwnd: u64, x: i32, y: i32, before: u64) -> Option<ToolResult> {
    (crate::input::mouse::child_at(hwnd, x, y) != before).then(|| {
        element_not_visible(format!(
            "The control at ({x},{y}) changed during cursor motion. No click was sent. \
             Check the new view before retrying."
        ))
    })
}

fn unanswered_scroll_refusal(
    scrolled: &Result<Option<(i32, i32)>, ()>,
    idx: usize,
    action_verb: &str,
) -> Option<ToolResult> {
    scrolled.is_err().then(|| {
        app_unresponsive_refusal(format!(
            "Element [{idx}] did not answer whether it scrolled into view within 4 s (its app \
             took longer, or has not returned an earlier UI Automation call), so {action_verb} \
             was refused before any input. Retry once the app responds."
        ))
    })
}

pub(crate) fn app_unresponsive_refusal(message: String) -> ToolResult {
    ToolResult::error(message.clone()).with_structured(json!({
        "status": "refused",
        "code": "app_unresponsive",
        "effect": "refused",
        "refusal": {
            "code": "app_unresponsive",
            "message": message,
        }
    }))
}

pub(crate) async fn refuse_if_window_unanswered(hwnd: u64, tool: &str) -> Option<ToolResult> {
    match tokio::task::spawn_blocking(move || crate::input::keyboard::post_target_answers(hwnd)).await {
        Ok(Ok(true)) => None,
        Ok(Ok(false)) => Some(app_unresponsive_refusal(format!(
            "Window {hwnd} did not answer within {} s, so {tool} sent no input. Retry once the app responds.",
            crate::input::keyboard::POST_TARGET_ANSWER_MS / 1000
        ))),
        Ok(Err(error)) => Some(ToolResult::error(error.to_string())),
        Err(error) => Some(ToolResult::error(format!("Window probe failed: {error}"))),
    }
}

/// Re-read `IsEnabled` on an admitted token target and refuse a disabled one
/// before any cursor or input work, as macOS does (`element_disabled`). The
/// snapshot's `enabled` can be stale. An element whose state cannot be read
/// is left to the tool; one whose app does not answer in time is refused.
pub(crate) async fn refuse_if_disabled(
    pid: u32,
    admitted: &Option<crate::uia::snapshot::RetainedElement>,
    tool: &str,
) -> Option<ToolResult> {
    is_enabled_refusal(read_is_enabled(pid, admitted).await?, true, pid, tool)
}

pub(crate) async fn refuse_if_unanswered(
    pid: u32,
    admitted: &Option<crate::uia::snapshot::RetainedElement>,
    tool: &str,
) -> Option<ToolResult> {
    is_enabled_refusal(read_is_enabled(pid, admitted).await?, false, pid, tool)
}

async fn read_is_enabled(
    pid: u32,
    admitted: &Option<crate::uia::snapshot::RetainedElement>,
) -> Option<Result<Option<bool>, ()>> {
    let element = admitted.clone()?;
    tokio::task::spawn_blocking(move || {
        crate::uia::windows_enum::element_is_enabled_bounded(pid, &element)
    })
    .await
    .ok()
}

pub(super) fn is_enabled_refusal(
    read: Result<Option<bool>, ()>,
    refuse_disabled: bool,
    pid: u32,
    tool: &str,
) -> Option<ToolResult> {
    match read {
        Err(()) => Some(app_unresponsive_refusal(format!(
            "Element did not answer whether it is enabled (its app took over 2 s, or has not \
             returned an earlier UI Automation call), so the {tool} was refused before any \
             input. Retry once the app responds."
        ))),
        Ok(Some(false)) if refuse_disabled => Some(element_disabled_refusal(pid, tool)),
        Ok(_) => None,
    }
}

/// Wait only for a pending Task View registration, before dispatching any
/// input. The caller still owns the guard across the whole background action.
pub(super) async fn background_guard(
    window: Option<u64>,
    protect: bool,
) -> Result<Option<crate::input::NoActivateGuard>, ToolResult> {
    let Some(window) = window.filter(|_| protect) else {
        return Ok(None);
    };
    crate::input::NoActivateGuard::for_action(window)
        .await
        .map(Some)
        .map_err(|cause| {
            cua_driver_core::delivery::background_unavailable_result_with_suggestion(
                format!("Background input refused: {cause}. No input was sent."),
                "background_unavailable",
                cause.to_string(),
                serde_json::json!({}),
                "Check the current window before retrying.",
            )
        })
}

/// The app can disable the owner during a cursor glide. UIA may still
/// report its child enabled, and a window message can still mutate it.
/// An admitted native control on an enabled owned dialog remains valid.
pub(super) fn refuse_blocked_window(
    pid: u32,
    hwnd: u64,
    admitted: Option<&crate::uia::snapshot::RetainedElement>,
    tool: &str,
) -> Option<ToolResult> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
    if unsafe { IsWindowEnabled(HWND(hwnd as *mut _)) }.as_bool() {
        return None;
    }
    let control = admitted.and_then(|e| e.cached_native_window_handle());
    if control.is_some_and(|h| crate::win32::windows::in_enabled_owned_dialog(pid, hwnd, h)) {
        return None;
    }
    Some(element_disabled_refusal(pid, tool))
}

pub(crate) fn element_disabled_refusal(pid: u32, tool: &str) -> ToolResult {
    ToolResult::error(format!(
        "refusing {tool}: the target or its window is disabled. Nothing was sent. \
         Check the new snapshot for a modal dialog before continuing."
    ))
    .with_structured(json!({
        "code": "element_disabled",
        "effect": "refused",
        "pid": pid,
        "action": tool,
    }))
}

pub(crate) fn minimized_element_refusal(
    hwnd: u64,
    idx: usize,
    cx: i32,
    cy: i32,
    action_verb: &str,
) -> Option<ToolResult> {
    crate::input::window_is_iconic(hwnd).then(|| {
        let message = format!(
            "Element [{idx}] resolves to ({cx},{cy}), which is the Win32 iconic \
             sentinel rather than a location on any display — window 0x{hwnd:x} \
             is minimized, so {action_verb} would \
             be posted off-screen and silently do nothing. Call bring_to_front \
             with this window_id to restore it, then re-snapshot with \
             get_window_state before retrying."
        );
        ToolResult::error(format!("refused (window_minimized): {message}")).with_structured(json!({
            "status": "refused",
            "code": "window_minimized",
            "effect": "refused",
            "refusal": {
                "code": "window_minimized",
                "message": message,
            }
        }))
    })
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

/// Glide `key`'s cursor to the screen point `(sx, sy)` without holding up the
/// calling action. A cursor not on screen yet is placed there directly.
///
/// `target` is the targeted element's screen rect `[x, y, width, height]`, or
/// `None` for pixel actions.
pub(crate) fn overlay_glide_to(key: &str, sx: f64, sy: f64, target: Option<[f64; 4]>) {
    if key.is_empty() || !crate::overlay::is_enabled(key) {
        return;
    }
    if crate::overlay::current_position(key).is_none() {
        let place = cursor_overlay::OverlayCommand::ClickPulse { x: sx, y: sy };
        crate::overlay::send_command(key.to_owned(), place);
        return;
    }
    crate::overlay::animate_cursor_to(key.to_owned(), sx, sy, target);
}

/// The admitted element's cached UIA/MSAA bounding rect as the overlay's
/// `[x, y, width, height]`, in the same screen space as its cached `center`
/// (and so as the glide point). `(dx, dy)` shifts it when the glide point
/// moved off the cached center (scroll-into-view re-resolution).
pub(crate) fn element_target_rect(
    element: Option<&crate::uia::snapshot::RetainedElement>,
    (dx, dy): (i32, i32),
) -> Option<[f64; 4]> {
    let (l, t, r, b) = element?.rect?;
    (r > l && b > t).then(|| {
        [
            (l + dx) as f64,
            (t + dy) as f64,
            (r - l) as f64,
            (b - t) as f64,
        ]
    })
}

use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef, ToolRegistry},
    window_target::{PidOnlyWindowTargetGuard, WindowTargetCandidate, WindowTargetCandidates},
};
use serde_json::{json, Value};
use std::sync::{Arc, RwLock};

use crate::uia::Snapshots;
use cursor_overlay::CursorRegistry;

use super::{check_permissions::CheckPermissionsTool, debug_window_info};

fn window_target_candidates_for_pid(
    windows: impl IntoIterator<Item = crate::win32::WindowInfo>,
    pid: u32,
) -> Vec<WindowTargetCandidate> {
    windows
        .into_iter()
        .filter(|window| window.pid == pid)
        .map(|window| WindowTargetCandidate {
            window_id: window.hwnd,
            transient_for: None,
            title: window.title,
            app_name: None,
            is_on_screen: window.is_on_screen,
        })
        .collect()
}

fn pid_window_target_candidates(pid: i64) -> Vec<WindowTargetCandidate> {
    let Ok(pid) = u32::try_from(pid) else {
        return Vec::new();
    };
    window_target_candidates_for_pid(crate::win32::list_windows_via_win32(Some(pid)), pid)
}

struct ExactPidWindowTargetGuard {
    inner: Box<dyn Tool>,
}

pub(crate) fn exact_window_ownership_result(
    pid: u32,
    window_id: u64,
    owner_pid: Option<u32>,
) -> Result<(), ToolResult> {
    match owner_pid {
        Some(owner_pid) if owner_pid == pid => Ok(()),
        Some(owner_pid) => Err(ToolResult::error(format!(
            "window_id {window_id} belongs to pid {owner_pid}, not pid {pid}; call list_windows for a \
             current pid and window_id."
        ))
        .with_structured(json!({
            "code": "window_target_mismatch",
            "effect": "refused",
            "pid": pid,
            "window_id": window_id,
            "owner_pid": owner_pid,
        }))),
        None => Err(ToolResult::error(format!(
            "window_id {window_id} is closed, stale, or invalid; call list_windows for a current pid \
             and window_id."
        ))
        .with_structured(json!({
            "code": "window_target_not_found",
            "effect": "refused",
            "pid": pid,
            "window_id": window_id,
        }))),
    }
}

#[async_trait]
impl Tool for ExactPidWindowTargetGuard {
    fn def(&self) -> &ToolDef {
        self.inner.def()
    }

    async fn protected_resource_ownership(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> cua_driver_core::tool::ProtectedResourceOwnership {
        self.inner
            .protected_resource_ownership(adapter_id, args)
            .await
    }

    async fn protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> Result<Option<Value>, cua_driver_core::tool::ProtectedResourceScopeError> {
        self.inner.protected_resource_scope(adapter_id, args).await
    }

    async fn validate_protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
        approved_scope: &Value,
    ) -> Result<(), cua_driver_core::tool::ProtectedResourceScopeError> {
        self.inner
            .validate_protected_resource_scope(adapter_id, args, approved_scope)
            .await
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        self.invoke_recorded(args, None).await
    }

    async fn invoke_recorded(
        &self,
        args: Value,
        click: Option<Arc<cua_driver_core::recording::DispatchClick>>,
    ) -> ToolResult {
        if args.get("scope").and_then(Value::as_str) != Some("desktop") {
            if let (Some(pid), Some(window_id)) = (
                args.get("pid").and_then(Value::as_u64),
                args.get("window_id").and_then(Value::as_u64),
            ) {
                let Ok(pid) = u32::try_from(pid) else {
                    return ToolResult::error("pid is outside the Windows process-id range.")
                        .with_structured(json!({
                            "code": "window_target_mismatch",
                            "effect": "refused",
                            "pid": pid,
                            "window_id": window_id,
                        }));
                };
                let owner_pid =
                    tokio::task::spawn_blocking(move || crate::win32::window_owner_pid(window_id))
                        .await
                        .ok()
                        .flatten();
                if let Err(result) = exact_window_ownership_result(pid, window_id, owner_pid) {
                    return result;
                }
            }
        }
        self.inner.invoke_recorded(args, click).await
    }
}

type PidWindowGuardParts = (
    WindowTargetCandidates,
    cua_driver_core::window_target::TokenPidResolver,
);

fn pid_window_guarded<T: Tool + 'static>(
    tool: T,
    (candidates, token_pid_resolver): &PidWindowGuardParts,
) -> Box<dyn Tool> {
    Box::new(ExactPidWindowTargetGuard {
        inner: Box::new(
            PidOnlyWindowTargetGuard::new(Box::new(tool), candidates.clone())
                .with_token_pid_resolver(token_pid_resolver.clone()),
        ),
    })
}

/// The cursor this call moves. A call without a lifecycle session has none.
pub(crate) fn resolve_cursor_key(call: &cua_driver_core::call::Call) -> String {
    call.cursor_key(cua_driver_contract::Platform::Windows)
}

pub(super) fn cursor_controls(state: &ToolState) -> cursor_overlay::tools::SessionCursors {
    use crate::overlay;
    use cursor_overlay::tools::{registry_sender, SessionCursors};
    let cursors = state.cursor_registry.clone();
    SessionCursors {
        disabled: (!state.cursor_overlay_enabled)
            .then_some(cua_driver_core::agent_cursor::OverlayUnavailableReason::NotEnabledByHost),
        platform: cua_driver_contract::Platform::Windows,
        ensure_ready: || Box::pin(overlay::OVERLAY.ready()),
        set_enabled: |key, enabled| Box::pin(overlay::set_enabled(key, enabled)),
        read: Box::new(move |key| {
            let remembered = cursors.get(key).and_then(|c| c.x.zip(c.y));
            (
                overlay::is_enabled(key),
                overlay::session_hotspot(key, remembered),
            )
        }),
        send: registry_sender(state.cursor_registry.clone(), overlay::send_command),
        views: &overlay::OVERLAY,
    }
}

use cua_driver_core::config_tools::DriverConfig;

pub struct ToolState {
    pub snapshots: Arc<Snapshots>,
    pub cursor_registry: Arc<CursorRegistry>,
    pub config: Arc<RwLock<DriverConfig>>,
    pub(crate) capture_bridge: Option<Arc<crate::capture_admission::WindowsCaptureBridge>>,
    /// Whether this runtime enabled the Windows cursor-overlay renderer.
    pub(crate) cursor_overlay_enabled: bool,
}

impl ToolState {
    #[cfg(test)]
    pub fn new(
        capture_service: Option<Arc<cua_driver_core::capture_runtime::CaptureService>>,
    ) -> Arc<Self> {
        Self::new_with_overlay(capture_service, false)
    }

    pub(crate) fn new_with_overlay(
        capture_service: Option<Arc<cua_driver_core::capture_runtime::CaptureService>>,
        cursor_overlay_enabled: bool,
    ) -> Arc<Self> {
        let snapshots = Arc::new(Snapshots::new());
        // A dialog is its own window but its UIA elements are nested in the
        // owner's tree, so the owner's tokens must accept the dialog's id.
        snapshots.set_window_owner_resolver(Arc::new(crate::win32::window_owner));
        Arc::new(Self {
            snapshots,
            cursor_registry: Arc::new(CursorRegistry::new()),
            config: Arc::new(RwLock::new(DriverConfig::load(
                super::get_window_state::WALK_LIMITS,
                1568,
            ))),
            capture_bridge: capture_service
                .map(crate::capture_admission::WindowsCaptureBridge::new),
            cursor_overlay_enabled,
        })
    }
}

pub(crate) fn screenshot_scale(
    state: &ToolState,
    call: &cua_driver_core::call::Call,
    pid: u32,
    window_id: Option<u64>,
) -> Result<f64, ToolResult> {
    state
        .snapshots
        .screenshot_scale(pid as i32, window_id, call)
}

/// Split a `launch_path` round-tripped from `list_apps` into a single
/// ShellExecuteEx `lpFile` token plus a trailing arguments string. Handles
/// three input shapes:
///   - bare path (`C:\Windows\notepad.exe`): returns `(path, "")`
///   - quoted-exe + args (`"C:\Path\chrome.exe" --foo --bar`): returns the
///     unquoted path + the rest
///   - AUMID / shell launch token (`shell:appsFolder\..!..`): returns the
///     whole string as the file token with empty args (the shell resolver
///     handles these directly)
///
/// Args are returned trimmed; their internal quoting is preserved as-is so
/// `--profile-directory="Profile 2"` survives.
pub(crate) fn split_launchable_target(s: &str) -> (String, String) {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return (String::new(), String::new());
    }
    // AUMID / shell launch tokens go through unchanged.
    if trimmed.starts_with("shell:") || trimmed.contains('!') {
        return (trimmed.to_owned(), String::new());
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        if let Some(close) = rest.find('"') {
            let path = &rest[..close];
            let args = rest[close + 1..].trim_start().to_owned();
            return (path.to_owned(), args);
        }
        // Unterminated quote — fall through and hand the whole thing back.
        return (trimmed.to_owned(), String::new());
    }
    // No quoting: be permissive. If the input contains a space and the
    // first whitespace-separated token names a `.exe`, treat it as
    // `<exe> <args>`. Otherwise hand the string back whole (lets bare paths
    // with embedded spaces still work — most installs put `Program Files`
    // shortcuts through the quoted branch above).
    if let Some(first_space) = trimmed.find(char::is_whitespace) {
        let (first, rest) = trimmed.split_at(first_space);
        if first.to_ascii_lowercase().ends_with(".exe") {
            return (first.to_owned(), rest.trim_start().to_owned());
        }
    }
    (trimmed.to_owned(), String::new())
}

/// Returns `true` when the launch target names a Chromium-based browser
/// — i.e. one whose hidden launch under `SW_SHOWNOACTIVATE` will trigger
/// renderer-occlusion throttling unless we inject the anti-throttling flags
/// below. See #1620.
///
/// Matches the executable basename (case-insensitive, with or without
/// `.exe`). Accepts bare names (the App Paths shortcut, e.g. `"msedge"`),
/// full paths (`"C:\...\msedge.exe"`), and round-tripped launch paths with
/// trailing arguments (`"\"C:\...\chrome.exe\" --foo"` — the first token is
/// matched via `split_launchable_target`).
pub(crate) fn is_chromium_browser_target(target: &str) -> bool {
    let (file, _) = split_launchable_target(target);
    let candidate = if file.is_empty() {
        target
    } else {
        file.as_str()
    };
    let lower = candidate.to_ascii_lowercase();
    let basename = lower
        .rsplit_once('\\')
        .map(|(_, b)| b)
        .or_else(|| lower.rsplit_once('/').map(|(_, b)| b))
        .unwrap_or(lower.as_str());
    let stem = basename.strip_suffix(".exe").unwrap_or(basename);
    matches!(
        stem,
        "msedge"
            | "chrome"
            | "brave"
            | "opera"
            | "vivaldi"
            | "chromium"
            | "thorium"
            | "iridium"
            | "browser" // Yandex Browser's exe is browser.exe
            | "arc"
    )
}

/// Resolve one HWND for both the optional focus click and the keystrokes.
pub(super) async fn keyboard_target(
    os: &super::backend::Native,
    pid: u32,
    window_id: Option<u64>,
    point: Option<(f64, f64)>,
    parent: &cua_driver_core::call::Call,
    foreground: bool,
) -> Result<u64, ToolResult> {
    let hwnd = input_window(pid, window_id).await?;
    if let Some(point) = point {
        cua_driver_core::os_backend::FocusClick {
            pid,
            window_id: Some(hwnd),
            point,
            parent,
            native: false,
        }
        .send(os, foreground)
        .await?;
    }
    Ok(hwnd)
}

pub(super) async fn input_window(pid: u32, hwnd_opt: Option<u64>) -> Result<u64, ToolResult> {
    if let Some(hwnd) = hwnd_opt {
        return Ok(hwnd);
    }
    cua_driver_core::desktop_state::spawn_blocking(move || crate::win32::list_windows(Some(pid)))
        .await
        .unwrap_or_default()
        .first()
        .map(|w| w.hwnd)
        .ok_or_else(|| {
            ToolResult::error(format!(
                "No windows found for pid {pid}. Provide window_id."
            ))
        })
}

fn wait_for_cached_element_keyboard_focus(
    admitted: &Option<crate::uia::snapshot::RetainedElement>,
    timeout: std::time::Duration,
) -> bool {
    let poll = std::time::Duration::from_millis(10);
    cua_driver_core::pacing::poll_until(timeout, poll, || {
        let element = admitted.as_ref()?;
        element.element_has_keyboard_focus()?.then_some(())
    })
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
    admitted: &Option<crate::uia::snapshot::RetainedElement>,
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
        || {
            admitted
                .as_ref()
                .and_then(|element| element.element_has_keyboard_focus())
        },
        || {
            admitted
                .as_ref()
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

// The standalone screenshot tools were removed in PR #1692.
// `get_window_state` is the canonical window-capture path and
// `get_desktop_state` handles full-display capture. The underlying functions
// (`crate::capture::screenshot_window_image_with_occlusion`,
// `screenshot_display_bytes`, etc.) and the WGC backend
// (`crate::wgc::screenshot_window_via_wgc`) are still in use by
// `GetWindowStateTool` — that's where the actual screenshot machinery
// lives now.

/// Fire UIA `InvokePattern.Invoke()` `count` times (min 2) in rapid succession
/// on a cached WinUI3 element. Two rapid Invokes land within the system
/// double-click time, so a Button's Click handler folds them into a
/// double-click (the harness records `last_action=double_click`).
///
/// This is the **only** background actuator that lands on a WinUI3 element: the
/// content island ignores posted `WM_*BUTTON` messages (measured: a posted
/// secondary click never fires `RightTapped`), and the synthetic pen/touch
/// injector click-activates the frame (8/8 foreground steals). UIA delivery
/// goes through the accessibility channel, not the input queue.
///
/// Contract: a XAML `Invoke` handler calls `SetFocus()` → `SetForegroundWindow(self)`,
/// which the `EnableWindow` UWP bypass does NOT gate (measured: a bare double
/// Invoke stole foreground). We therefore hold the frame **non-activatable**
/// (`WS_EX_NOACTIVATE`, via `NoActivateGuard`) for the whole burst, which is
/// what makes Windows refuse the self-activation — the same guard the click handler
/// already relies on for single-click. Runs blocking COM, so call inside
/// `spawn_blocking`. Returns `Some(Ok)` on success, `Some(Err)` if Invoke
/// failed, `None` if the element isn't cached or has no InvokePattern.
fn winui3_uia_multi_invoke(
    admitted: &Option<crate::uia::snapshot::RetainedElement>,
    hwnd: u64,
    count: usize,
) -> Option<anyhow::Result<()>> {
    let guard = admitted.as_ref().filter(|element| element.is_uia())?;
    let ptr = guard.as_ptr();
    use windows::core::Interface;
    use windows::Win32::UI::Accessibility::{
        IUIAutomationElement, IUIAutomationInvokePattern, UIA_InvokePatternId,
    };
    // Hold the frame non-activatable so the XAML Invoke handler's
    // SetFocus()→SetForegroundWindow(self) is refused for the whole burst.
    let _noact =
        crate::input::NoActivateGuard::arm(windows::Win32::Foundation::HWND(hwnd as *mut _));
    let elem: IUIAutomationElement = unsafe { IUIAutomationElement::from_raw(ptr as *mut _) };
    let outcome: Option<anyhow::Result<()>> = (|| {
        let pattern = unsafe { elem.GetCurrentPattern(UIA_InvokePatternId) }.ok()?;
        let inv = pattern.cast::<IUIAutomationInvokePattern>().ok()?;
        let n = count.max(2);
        let mut res = Ok(());
        for i in 0..n {
            let r = crate::uia::fg_bypass::run_with_uwp_bypass(hwnd as isize, || unsafe {
                inv.Invoke()
            });
            if let Err(e) = r {
                res = Err(anyhow::anyhow!("UIA Invoke #{i}: {e}"));
                break;
            }
            if i + 1 < n {
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
        }
        Some(res)
    })();
    // The cache owns this element's ref (AddRef'd under the cache lock by
    // get_element_retained); `from_raw` took ownership without AddRef, so forget
    // it to avoid double-releasing the cache's ref.
    std::mem::forget(elem);
    outcome
}

/// Background click resolution for WinUI3 (`WinUIDesktopWin32WindowClass`):
///
///  - **double-click (left)** on a cached InvokePattern element → a double UIA
///    Invoke (lands + holds the no-foreground contract; see
///    [`winui3_uia_multi_invoke`]).
///  - **everything else** — right/middle click, double-click without an
///    invokable cached element — cannot both land AND hold the
///    contract on WinUI3: UIA has no right-click analogue, the content
///    island ignores posted `WM_*BUTTON`, and the pointer injector
///    click-activates the frame. So we return the structured
///    `background_unavailable` error (the honest result — the caller can retry
///    that action with `delivery_mode:"foreground"`) instead of a silent
///    no-op that reports false success.
///
/// Returns `None` for non-WinUI3 targets (caller falls through to its normal
/// routing).
pub(crate) async fn winui3_background_gesture(
    admitted: &Option<crate::uia::snapshot::RetainedElement>,
    pid: u32,
    hwnd: u64,
    idx: Option<usize>,
    count: usize,
    button: &str,
) -> Option<ToolResult> {
    let is_w = tokio::task::spawn_blocking({
        let admitted = admitted.clone();
        move || {
            let _admission = &admitted;
            crate::input::delivery::is_winui3_target_window(hwnd)
        }
    })
    .await
    .unwrap_or(false);
    if !is_w {
        return None;
    }
    if count >= 2 && button == "left" {
        if let Some(idx) = idx {
            let uia = tokio::task::spawn_blocking({
                let admitted = admitted.clone();
                move || {
                    let _admission = &admitted;
                    winui3_uia_multi_invoke(&admitted, hwnd, count)
                }
            })
            .await
            .ok()
            .flatten();
            if let Some(Ok(())) = uia {
                return Some(ToolResult::text(format!(
                    "✅ Double-invoked WinUI3 element [{idx}] x{count} via UIA \
                     (pid {pid}, background, no foreground swap)."
                )));
            }
        }
    }
    Some(crate::input::delivery::background_unavailable_error(
        hwnd,
        crate::input::delivery::EventKind::MouseClick,
    ))
}

/// Read the primary display size in PHYSICAL pixels.
///
/// With permonitorv2 DPI awareness (set in cua-driver.manifest),
/// `SM_CXSCREEN` / `SM_CYSCREEN` already return physical pixels — the same
/// coordinate space screenshots and pixel clicks use on Windows. Shared by
/// desktop metadata and screenshot reads.
pub(crate) fn physical_screen_size() -> (i32, i32) {
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
    unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) }
}

// ── registry builder ──────────────────────────────────────────────────────────

pub(crate) fn build_registry_with_provider_and_overlay(
    provider: Option<std::sync::Arc<dyn cua_driver_core::consent::ProtectedConsentProvider>>,
    host_owns_permission_ux: bool,
    host_bundle_id: Option<String>,
    cursor_overlay_enabled: bool,
) -> ToolRegistry {
    crate::pin_mta_or_warn();
    let mut r = ToolRegistry::new_with_protected_consent_provider(provider);
    let state = ToolState::new_with_overlay(Some(r.capture_service()), cursor_overlay_enabled);
    r.set_observations(state.snapshots.clone());
    r.set_window_identity_resolver(Arc::new(|pid, window_id| {
        crate::win32::hosted_app_pid(u32::try_from(pid).ok()?, window_id).map(i64::from)
    }));
    // Snapshot running PIDs directly from ToolHelp so `launch_app` ownership
    // tracking does not trigger `list_apps`'s uncached Start Menu and WinRT
    // package catalog scan on every launch (#9740). Fail closed (`None`) if
    // the snapshot returns no processes.
    r.set_running_pids_resolver(Arc::new(|| {
        let pids: std::collections::BTreeSet<i64> = crate::win32::list_processes()
            .into_iter()
            .filter_map(|p| (p.pid != 0).then_some(i64::from(p.pid)))
            .collect();
        (!pids.is_empty()).then_some(pids)
    }));
    cursor_overlay::tools::bind_sessions(
        &mut r,
        state.cursor_registry.clone(),
        &crate::overlay::OVERLAY,
        crate::overlay::remove_cursor,
        crate::overlay::revive_cursor,
    );
    cua_driver_core::observations::register_runtime_store(&state.snapshots);
    cua_driver_core::video::set_video_backend(|output_path| {
        cua_driver_core::video::ffmpeg::record(
            output_path,
            30,
            crate::capture::screenshot_virtual_desktop,
        )
    });

    let pid_window_candidates: PidWindowGuardParts = (
        Arc::new(pid_window_target_candidates),
        state.snapshots.token_pid_resolver(),
    );
    use cua_driver_core::os_backend::{self, Operation::*};
    os_backend::register(
        &mut r,
        super::backend::Native {
            state: state.clone(),
        },
        Arc::new(crate::clipboard::WindowsClipboard::new()),
        (
            Menu,
            cua_driver_core::tool::handler(
                debug_window_info::def(),
                debug_window_info::debug_window_info,
            ),
        ),
        |tool| match tool.operation {
            Activate | Click | Drag | TypeText | PressKey | SetValue | Scroll => {
                pid_window_guarded(tool, &pid_window_candidates)
            }
            _ => Box::new(tool),
        },
    );
    r.register(Box::new(CheckPermissionsTool::new(
        host_owns_permission_ux,
        host_bundle_id,
    )));
    // `health_report` — single-call cross-platform driver diagnostics.
    // Stable schema_version="1" contract for downstream consumers. Windows skips
    // tcc_* and bundle_identity with "not applicable on Windows".
    r.register(Box::new(
        cua_driver_core::health_report::HealthReportTool::new(std::sync::Arc::new(
            crate::health_report::WindowsHealthProvider,
        )),
    ));
    cua_driver_core::config_tools::register(
        &mut r,
        state.config.clone(),
        None,
        super::get_window_state::WALK_LIMITS,
        cursor_overlay::cursor_options::SavedCursorDefaults,
        |args| {
            let call = cua_driver_core::call::Call::parse(args);
            crate::overlay::is_enabled(&resolve_cursor_key(&call))
        },
    );
    let browser_engine = cua_driver_core::browser::BrowserEngine::new_with_runtime_services(
        std::sync::Arc::new(crate::browser_platform::WindowsBrowserPlatform),
        r.approval_broker(),
        r.protected_resource_ownership(),
    );
    cua_driver_core::browser::register_browser_tools(&browser_engine, &mut r);
    r.register_recording_tools();
    r.register_session_tools();
    r
}

#[cfg(test)]
pub(crate) fn live_uia_root_snapshot() -> crate::uia::snapshot::UiaSnapshot {
    use windows::core::Interface;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    };
    use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};
    static ROOT_READ: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _serial = ROOT_READ
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let root = unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let uia: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).unwrap();
        uia.GetRootElement().unwrap()
    };
    let node = crate::uia::UiaNode {
        element_index: Some(0),
        control_type: "Pane".to_owned(),
        name: None,
        value: None,
        automation_id: None,
        help_text: None,
        actions: Vec::new(),
        enabled: Some(true),
        selected: None,
        is_password: None,
        element_ptr: root.into_raw() as usize,
        center_x: 0,
        center_y: 0,
        rect: None,
        msaa_role: None,
        depth: 0,
        parent_element_index: None,
        in_web_content: false,
    };
    crate::uia::snapshot::UiaSnapshot::from_nodes(
        &mut [node],
        crate::uia::snapshot::SnapshotKind::Uia,
    )
}

#[cfg(test)]
mod is_enabled_refusal_tests {
    use super::is_enabled_refusal;
    use cua_driver_core::observations::SnapshotPayload;

    fn code(refusal: Option<cua_driver_core::protocol::ToolResult>) -> Option<String> {
        refusal.map(|result| {
            result.structured_content.expect("structured refusal")["code"]
                .as_str()
                .expect("refusal code")
                .to_owned()
        })
    }

    #[test]
    fn the_element_tools_refuse_an_unanswered_read_and_only_some_refuse_a_disabled_one() {
        for refuse_disabled in [true, false] {
            assert_eq!(
                code(is_enabled_refusal(Err(()), refuse_disabled, 1, "click")).as_deref(),
                Some("app_unresponsive")
            );
            assert_eq!(
                code(is_enabled_refusal(Ok(None), refuse_disabled, 1, "click")),
                None
            );
            assert_eq!(
                code(is_enabled_refusal(
                    Ok(Some(true)),
                    refuse_disabled,
                    1,
                    "click"
                )),
                None
            );
        }
        assert_eq!(
            code(is_enabled_refusal(Ok(Some(false)), true, 1, "click")).as_deref(),
            Some("element_disabled")
        );
        assert_eq!(
            code(is_enabled_refusal(Ok(Some(false)), false, 1, "scroll")),
            None
        );
    }

    #[test]
    fn only_an_unanswered_scroll_into_view_refuses_with_app_unresponsive() {
        assert_eq!(
            code(super::unanswered_scroll_refusal(&Err(()), 3, "clicking")).as_deref(),
            Some("app_unresponsive")
        );
        assert_eq!(
            code(super::unanswered_scroll_refusal(&Ok(None), 3, "clicking")),
            None
        );
        assert_eq!(
            code(super::unanswered_scroll_refusal(
                &Ok(Some((1, 2))),
                3,
                "clicking"
            )),
            None
        );
    }

    #[tokio::test]
    #[ignore = "needs a live UIA root (interactive desktop); drives the per-process gate"]
    async fn a_busy_is_enabled_read_refuses_before_any_input() {
        let pid = u32::MAX - 4;
        let element = super::live_uia_root_snapshot().retain(0);
        assert!(element.is_some());

        let release = crate::uia::windows_enum::hold_process_gate(pid);
        let refusal = super::refuse_if_disabled(pid, &element, "click").await;
        release.send(()).unwrap();
        assert_eq!(
            code(refusal).as_deref(),
            Some("app_unresponsive"),
            "a busy IsEnabled read refuses the action"
        );
    }
}

#[cfg(test)]
mod pid_window_target_tests {
    use super::*;
    use cua_driver_core::window_target::{resolve_pid_window_target, PidWindowTargetResolution};

    fn window(hwnd: u64, pid: u32) -> crate::win32::WindowInfo {
        crate::win32::WindowInfo {
            hwnd,
            pid,
            title: format!("Document {hwnd}"),
            x: 0,
            y: 0,
            width: 640,
            height: 480,
            is_on_screen: true,
            minimized: false,
        }
    }

    #[test]
    fn same_pid_sibling_windows_are_ambiguous() {
        let candidates =
            window_target_candidates_for_pid([window(7, 42), window(8, 42), window(9, 99)], 42);
        assert!(matches!(
            resolve_pid_window_target(candidates),
            PidWindowTargetResolution::Ambiguous(windows)
                if windows.iter().map(|window| window.window_id).collect::<Vec<_>>() == [7, 8]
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
    use super::refuse_blocked_window;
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
        let state = super::ToolState::new(None);
        let result = state
            .tool(cua_driver_core::os_backend::Operation::Click)
            .invoke(serde_json::json!({
                "pid":std::process::id(), "window_id":hwnd, "session":"hover-test",
                "button":"none", "x":12, "y":15, "_native_window_pixels":true
            }))
            .await;
        unsafe { DestroyWindow(window).unwrap() };
        assert_ne!(expected, (12, 15));
        assert_ne!(result.is_error, Some(true));
        let cursor = state.cursor_registry.get("hover-test").unwrap();
        assert_eq!(
            cursor.x.zip(cursor.y),
            Some((f64::from(expected.0), f64::from(expected.1)))
        );
    }

    #[test]
    fn a_new_child_at_the_click_point_refuses_only_the_covered_point() {
        let parent = window(None, WS_POPUP, 100);
        let hwnd = parent.0 as u64;
        let before = crate::input::mouse::child_at(hwnd, 5, 5);
        let recheck = || super::refuse_changed_pixel_target(hwnd, 5, 5, before);
        assert_eq!(before, hwnd);
        assert!(recheck().is_none());
        let child = window(Some(parent), WS_CHILD | WS_VISIBLE, 30);
        let refusal = recheck().unwrap().structured_content.unwrap();
        assert_eq!(refusal["code"], "element_not_visible");
        assert_eq!(refusal["effect"], "refused");
        assert!(super::refuse_changed_pixel_target(hwnd, 50, 50, before).is_none());
        unsafe { DestroyWindow(child) }.unwrap();
        assert!(recheck().is_none());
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
        let check = || super::prepare_pixel_click(pid, hwnd, "", (5, 5), "click");
        assert!(ClickAnchor::scope(Some(anchor), check()).await.is_none());
        let child = window(Some(parent), WS_CHILD | WS_VISIBLE, 30);
        let refusal = ClickAnchor::scope(Some(anchor), check())
            .await
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(refusal["code"], "element_not_visible");
        assert_eq!(refusal["effect"], "refused");
        // A subsequent dispatch is independent of the earlier plan.
        assert!(check().await.is_none());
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
            assert!(check(owner.0 as u64).is_none());
            let _ = EnableWindow(owner, false);
            let refusal = check(owner.0 as u64).unwrap().structured_content.unwrap();
            assert_eq!(refusal["code"], "element_disabled");
            assert_eq!(refusal["effect"], "refused");
            assert!(check(dialog.0 as u64).is_none());
            let _ = EnableWindow(owner, true);
            assert!(check(owner.0 as u64).is_none());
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

    use super::ToolState;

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
        let state = ToolState::new(None);
        let pid = std::process::id();

        let hung = [
            timed(
                &state.tool(cua_driver_core::os_backend::Operation::PressKey),
                json!({ "pid": pid, "window_id": hwnd, "key": "a" }),
            )
            .await,
            timed(
                &state.tool(cua_driver_core::os_backend::Operation::PressKey),
                json!({ "pid": pid, "window_id": hwnd, "key": "f5" }),
            )
            .await,
            timed(
                &state.tool(cua_driver_core::os_backend::Operation::TypeText),
                json!({ "pid": pid, "window_id": hwnd, "text": "hi" }),
            )
            .await,
        ];
        wait_until(HANG * 2, || awake.load(Ordering::SeqCst));
        let received_while_hung = keys.load(Ordering::SeqCst);
        let (answered, _) = timed(
            &state.tool(cua_driver_core::os_backend::Operation::PressKey),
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
        let state = ToolState::new(None);
        let pid = std::process::id();

        for (result, _) in [
            timed(
                &state.tool(cua_driver_core::os_backend::Operation::PressKey),
                json!({ "pid": pid, "window_id": hwnd, "key": "a" }),
            )
            .await,
            timed(
                &state.tool(cua_driver_core::os_backend::Operation::PressKey),
                json!({ "pid": pid, "window_id": hwnd, "key": "f5" }),
            )
            .await,
            timed(
                &state.tool(cua_driver_core::os_backend::Operation::TypeText),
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

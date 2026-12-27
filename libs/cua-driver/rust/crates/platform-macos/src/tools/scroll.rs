// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

#[cfg(test)]
use async_trait::async_trait;
use cua_driver_contract::{ScrollBy, ScrollDirection};
use cua_driver_core::background_input::BackgroundAction;
use cua_driver_core::desktop_state::{spawn_blocking, Dispatch};
use cua_driver_core::pacing::poll_until;
use cua_driver_core::protocol::ToolResult;
#[cfg(test)]
use cua_driver_core::tool::Tool;
#[cfg(test)]
use cua_driver_core::tool::ToolDef;

use crate::ax::bindings::{
    copy_children, copy_element_attr, copy_string_attr, kAXErrorSuccess, perform_action,
    AXUIElementRef, Ax,
};
use crate::events::{AxSignal, AxWait};
use crate::input::mouse::Aim;
use crate::key_focus_guard::KEY_FOCUS;
use crate::windows::window_bounds_by_id;
use cursor_overlay::{OverlayCommand, OVERLAY};

use super::action_common::{run_guarded, run_input};

#[cfg(test)]
use super::ToolState;

/// Per-notch pixel step for the wheel path. `page` rolls a screenful-ish chunk,
/// `line` a few text lines — tuned to feel like a real wheel notch. Runtime
/// tuning deferred (host is screen-recording); centralized here for one-line edits.
const WHEEL_STEP_LINE_PX: i32 = 120;
const WHEEL_STEP_PAGE_PX: i32 = 600;
const SCROLL_PRE_FOCUS_SETTLE: std::time::Duration = std::time::Duration::from_millis(30);
const SCROLL_KEY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

fn keyboard_fallback_action() -> BackgroundAction {
    super::window_keyboard_action(BackgroundAction::GenericKey)
}

fn dispatch_scroll_keystrokes(
    amount: usize,
    mut send_one: impl FnMut() -> anyhow::Result<bool>,
    mut pause: impl FnMut(),
    stopped_message: impl FnOnce(usize, usize) -> String,
) -> anyhow::Result<()> {
    for sent in 0..amount {
        if !send_one()? {
            anyhow::bail!("{}", stopped_message(sent, amount));
        }
        if sent + 1 < amount {
            pause();
        }
    }
    Ok(())
}

fn scroll_panel_closed_message(sent: usize, total: usize) -> String {
    if sent == 0 {
        "the panel closed before the scroll key was sent, so nothing was sent".to_string()
    } else {
        format!("the panel closed after {sent} of {total} scroll key(s), so scrolling stopped")
    }
}

fn scroll_focus_lost_message(pid: i32, wid: u32, sent: usize, total: usize) -> String {
    if sent == 0 {
        format!(
            "window {wid} lost keyboard focus to another window of pid {pid} before any scroll \
             key was sent, so nothing was sent"
        )
    } else {
        format!(
            "window {wid} lost keyboard focus to another window of pid {pid} after {sent} of \
             {total} scroll key(s), so scrolling stopped"
        )
    }
}

/// Post `amount` scroll keys for a background, window-addressed call.
///
/// Resolves an attached Open and Save Panel Service sheet once before the loop
/// (matching `type_text` and `press_key::press_background_key`) rather than
/// per key, so if the panel closes mid-scroll the remaining keys stop instead
/// of spilling into the host window. Otherwise checks that no sibling window
/// took keyboard focus immediately before each key-down.
fn send_background_scroll_keystrokes(
    pid: i32,
    wid: u32,
    key: &str,
    amount: usize,
) -> anyhow::Result<()> {
    if let Some(route) = crate::windows::PanelRoute::find(pid, Some(wid), true) {
        return dispatch_scroll_keystrokes(
            amount,
            || {
                crate::input::keyboard::press_key_while(route.recipient, key, &[], || {
                    route.holds(pid, Some(wid))
                })
            },
            || std::thread::sleep(SCROLL_KEY_INTERVAL),
            scroll_panel_closed_message,
        );
    }
    dispatch_scroll_keystrokes(
        amount,
        || {
            crate::input::keyboard::press_key_while(pid, key, &[], || {
                !crate::input::skylight::sibling_window_focused(pid, wid)
            })
        },
        || std::thread::sleep(SCROLL_KEY_INTERVAL),
        |sent, total| scroll_focus_lost_message(pid, wid, sent, total),
    )
}

/// The exact-window gate of one background scroll, proved again for each
/// action it tries.
#[derive(Clone, Copy)]
struct Gate {
    pid: i32,
    /// `None` when nothing is gated: foreground delivery, or no window.
    window: Option<u32>,
    element: Option<usize>,
}

impl Gate {
    async fn admit(self, action: BackgroundAction) -> Result<(), ToolResult> {
        match self.window {
            Some(wid) => {
                super::gate_background_window_action(self.pid, wid, self.element, action).await
            }
            None => Ok(()),
        }
    }
}

/// Wheel point for an element: the center of its part inside the window, or
/// the center of the whole element when the window is unknown or they do not
/// overlap (the background guard then refuses it as outside the window).
fn element_wheel_point(rect: [f64; 4], window: Option<[f64; 4]>) -> (f64, f64) {
    let [x, y, w, h] = window
        .and_then(|window| intersect(rect, window))
        .unwrap_or(rect);
    (x + w / 2.0, y + h / 2.0)
}

/// The part of rect `a` (`[x, y, w, h]`) inside `b`, if any.
fn intersect(a: [f64; 4], b: [f64; 4]) -> Option<[f64; 4]> {
    let (x, y) = (a[0].max(b[0]), a[1].max(b[1]));
    let w = (a[0] + a[2]).min(b[0] + b[2]) - x;
    let h = (a[1] + a[3]).min(b[1] + b[3]) - y;
    (w > 0.0 && h > 0.0).then_some([x, y, w, h])
}

/// Refusal for a background scroll of an Electron or Chromium window, which
/// drops background wheel events and keystrokes.
fn chromium_scroll_refusal() -> ToolResult {
    cua_driver_core::delivery::background_unavailable_result_with_suggestion(
        "Not scrolled: this Electron/Chromium window drops background wheel events and \
         keystrokes, so nothing was sent. Scroll the page with the browser tool (CDP) when the \
         tab can be bound. Otherwise, if the user allows the window to come forward, call \
         bring_to_front and scroll again, or retry with delivery_mode:\"foreground\" (same \
         window_id, element_token or x,y).",
        "background_unavailable",
        "Electron/Chromium windows drop background wheel events and keystrokes on macOS",
        serde_json::json!({ "effect": "refused" }),
        "Scroll the page with the browser tool (CDP), or find the item with a get_window_state \
         query and act on it by element_token. Use bring_to_front or \
         delivery_mode:\"foreground\" only if the user allows the window to come forward.",
    )
}

/// Resolve a desktop-scope `scroll` point into logical screen points.
///
/// Refuses with `screenshot_context_missing` when no `get_desktop_state`
/// capture is recorded for the calling session (unless bypassed by a non-null
/// `capture_id` or trusted in-process native pixels) so callers cannot
/// silently calibrate against uncapped physical pixels and then jump to the
/// downsized `get_desktop_state` image space after their first capture.
fn resolve_desktop_scroll_point(
    call: &cua_driver_core::call::Call,
    x: f64,
    y: f64,
    scale_factor: impl FnOnce() -> f64,
) -> Result<(f64, f64), ToolResult> {
    cua_driver_core::desktop_capture_scale::require_desktop_state("scroll", call)?;
    Ok(super::desktop_screenshot_point_for_scale(
        x,
        y,
        scale_factor(),
    ))
}

impl super::backend::Native {
    pub(super) async fn deliver_scroll(
        &self,
        input: cua_driver_core::os_backend::Input<Self, cua_driver_core::os_backend::Scroll>,
    ) -> ToolResult {
        use cua_driver_core::os_backend::{Input, Scroll};
        let Input {
            call,
            action,
            desktop,
            pid,
            window_id,
            element: resolved,
            point,
        } = input;
        let Scroll {
            direction,
            by,
            amount,
        } = action;
        let step = if by == ScrollBy::Page {
            WHEEL_STEP_PAGE_PX
        } else {
            WHEEL_STEP_LINE_PX
        };
        // Quartz wheel deltas point in the opposite direction to content coordinates.
        let (dx, dy) = action.delta(step);
        let (delta_y, delta_x) = (-dy, -dx);
        let key = match (by, direction) {
            (ScrollBy::Page, ScrollDirection::Down) => "pagedown",
            (ScrollBy::Page, ScrollDirection::Up) => "pageup",
            _ => direction.as_str(),
        };
        let by = by.as_str();
        if desktop {
            let (x, y) = point.expect("desktop scroll requires a point");
            let direction = direction.as_str();
            let (x, y) = match resolve_desktop_scroll_point(&call, x, y, || {
                super::get_desktop_state::main_screen_size().map_or(1.0, |(_, _, s)| s)
            }) {
                Ok(point) => point,
                Err(refusal) => return refusal,
            };
            if let Some(refusal) =
                super::desktop_pointer_guard::check("scroll", &call, vec![(x, y)]).await
            {
                return refusal;
            }
            let prompt = call.prompt;
            let scrolled = run_input("desktop scroll", move || {
                crate::input::mouse::scroll_wheel_desktop(prompt, x, y, delta_y, delta_x, amount)
            })
            .await;
            return match scrolled {
                Ok(()) => ToolResult::text(format!(
                    "Scrolled desktop {direction} by {by} × {amount} at ({x:.1}, {y:.1})."
                ))
                .with_structured(serde_json::json!({
                    "scope": "desktop",
                    "path": "hid",
                    "effect": "unverifiable"
                })),
                Err(failure) => failure,
            };
        }
        let pid = pid as i32;
        let delivery_mode = call.delivery;
        let direction = direction.as_str();
        let chromium_browser = !delivery_mode.is_foreground()
            && super::type_text::is_chromium_identity(
                &crate::apps::bundle_id_for_pid(pid).unwrap_or_default(),
            );
        let (_, window_id, pre_focus_guard) = resolved.into_parts(window_id);
        let window_id = match super::native_window_id(window_id) {
            Ok(window_id) => window_id,
            Err(error) => return error,
        };
        let pre_focus_ptr: Option<usize> = pre_focus_guard.as_ref().map(|g| g.as_ptr());

        let gate = Gate {
            pid,
            window: window_id.filter(|_| !delivery_mode.is_foreground()),
            element: pre_focus_ptr,
        };

        // AppKit exposes vertical scroll-bar buttons beneath the text area's
        // AXScrollArea parent. Pressing those controls is a true
        // background-safe scroll: no activation, z-order change, or cursor move.
        if matches!(direction, "up" | "down") {
            if let (Some(element_guard), Some(wid)) = (pre_focus_guard.clone(), window_id) {
                if let Err(refusal) = gate.admit(BackgroundAction::AxSemantic).await {
                    return refusal;
                }
                let foreground = delivery_mode.is_foreground();
                let ax_result = spawn_blocking(move || -> anyhow::Result<(bool, bool)> {
                    let element = element_guard.as_ptr() as AXUIElementRef;
                    let scroll =
                        || unsafe { scroll_native_text_area(pid, element, direction, by, amount) };
                    if !foreground {
                        return Ok((scroll(), false));
                    }
                    let mut delivered = false;
                    let fronted = crate::input::skylight::with_foreground_assist(pid, wid, || {
                        delivered = scroll();
                        // The app scrolls before it answers the press; let it
                        // finish that turn while it is still in front.
                        crate::ax::bindings::main_thread_turn(
                            pid,
                            std::time::Duration::from_millis(100),
                        );
                        Ok(())
                    })?;
                    Ok((delivered, fronted))
                })
                .await;
                match ax_result {
                    Ok(Ok((true, fronted))) => {
                        return ToolResult::text(format!(
                        "✅ Scrolled native macOS control {direction} by {by} × {amount} through AX."
                    ))
                    .with_structured(serde_json::json!({
                        "path": if fronted { "ax_fg" } else { "ax" },
                        "verified": false,
                        "effect": "unverifiable"
                    }));
                    }
                    Ok(Ok((false, _))) => {}
                    Ok(Err(error)) => {
                        return ToolResult::error(format!("Native AX scroll failed: {error}"));
                    }
                    Err(error) => {
                        return ToolResult::error(format!("Native AX scroll task failed: {error}"));
                    }
                }
            }
        }

        // Chromium renderers drop background wheel events and keystrokes. The
        // exception is a Chrome-family browser whose target window is in front.
        let mut pre_scroll_windows = crate::windows::OnScreenWindows::default();
        if !delivery_mode.is_foreground()
            && (crate::browser::is_electron(pid)
                || (chromium_browser
                    && !wheel_reaches_window_in(pid, window_id, &mut pre_scroll_windows)))
        {
            if let Err(refusal) = gate.admit(BackgroundAction::AxSemantic).await {
                return refusal;
            }
            return chromium_scroll_refusal();
        }

        // ── Targeted wheel path ─────────────────────────────────────────────
        // An element (preferred) or a window-local x,y sends a mouse-wheel event
        // to that screen point, and the renderer's hit test delivers it to what
        // is there. Only this scrolls a nested overflow:auto region that never
        // takes keyboard focus.
        let wheel_target: Option<Aim> = if let Some(guard) = pre_focus_guard.clone() {
            // AXScrollToVisible changes the app, so prove first that the cached
            // element still belongs to the requested window.
            if let Err(refusal) = gate.admit(BackgroundAction::AxSemantic).await {
                return refusal;
            }
            spawn_blocking(move || {
                let element = guard.as_ptr() as AXUIElementRef;
                // Web content below the page viewport has a frame outside the
                // window, where a wheel event would miss it.
                let read = || unsafe { crate::ax::bindings::element_screen_rect(element) };
                let before = read();
                let scrolled =
                    unsafe { perform_action(element, "AXScrollToVisible") } == kAXErrorSuccess;
                let rect = scrolled
                    .then(|| settled_move(before, read))
                    .flatten()
                    .or_else(read)?;
                let bounds = window_id.and_then(window_bounds_by_id);
                let window = bounds.as_ref().map(|b| [b.x, b.y, b.width, b.height]);
                let point = element_wheel_point(rect, window);
                Some(match window_id.zip(bounds.as_ref()) {
                    Some((wid, bounds)) => Aim::over(wid, point, bounds),
                    None => Aim::desktop(point.0, point.1),
                })
            })
            .await
            .ok()
            .flatten()
        } else if let Some((mut cx, mut cy)) = point {
            // Window-local screenshot pixels need a window to anchor them.
            let Some(wid) = window_id else {
                return ToolResult::error(
                    "window_id is required when scrolling by window-local x,y pixels.".to_string(),
                );
            };
            let ratio = match super::screenshot_scale(&self.state, &call, pid, window_id) {
                Ok(ratio) => ratio,
                Err(refusal) => return refusal,
            };
            cx *= ratio;
            cy *= ratio;
            match super::px_frame::resolve_or_refuse(pid, wid).await {
                Ok(frame) => {
                    let (screen, local) = frame.to_screen(cx, cy);
                    Some(Aim::in_window(wid, screen, local))
                }
                Err(refusal) => return refusal,
            }
        } else {
            None
        };

        if let Some(aim) = wheel_target {
            let (screen_x, screen_y) = aim.screen;
            if !delivery_mode.is_foreground() {
                if let Some(((wid, local), bounds)) = aim
                    .window
                    .and_then(|window| Some((window, window_bounds_by_id(window.0)?)))
                {
                    if let Err(refusal) =
                        super::px_frame::refuse_outside("scroll", wid, local, &bounds)
                    {
                        return refusal;
                    }
                }
                // The semantic gate above does not authorize pointer delivery.
                if let Err(refusal) = gate.admit(BackgroundAction::WindowPointer).await {
                    return refusal;
                }
            }
            let cursor_key = super::cursor_tools::resolve_cursor_key(&call);
            // Pin + glide the agent-cursor overlay to the target for visibility
            // (overlay only — does NOT move the hardware cursor). Mirrors click.
            if let Some(wid) = window_id {
                OVERLAY.send(&cursor_key, OverlayCommand::PinAbove(wid as u64));
            }
            self.state
                .cursor_registry
                .aim(&cursor_key, screen_x, screen_y);

            // A browser can leave the front during admission and the cursor
            // animation, so read the window order again.
            pre_scroll_windows.clear();
            if chromium_browser && !wheel_reaches_window_in(pid, window_id, &mut pre_scroll_windows)
            {
                return chromium_scroll_refusal();
            }

            let fg = delivery_mode.is_foreground() && window_id.is_some();
            let (result, changes) = run_guarded(
                Some(pid),
                KEY_FOCUS.prior(),
                "scroll.CGScrollWheel",
                &mut pre_scroll_windows,
                move || {
                    let wheel =
                        || crate::input::mouse::scroll_wheel_at(pid, aim, delta_y, delta_x, amount);
                    // Foreground: brief front → wheel → restore prior frontmost.
                    match window_id.filter(|_| fg) {
                        Some(wid) => {
                            crate::input::skylight::with_foreground_assist(pid, wid, wheel)
                                .map(drop)
                        }
                        None => wheel(),
                    }
                },
            )
            .await;
            let mode_label = if fg {
                " (delivery_mode:foreground)"
            } else {
                ""
            };
            return match result {
                Ok(()) => changes.result(format!("✅ Sent {direction} scroll by {by} × {amount} via pixel wheel at \
                     ({screen_x:.0}, {screen_y:.0}){mode_label} (background CGEvent; not \
                     driver-verified — confirm via screenshot)."), serde_json::json!({
                    "path": if fg { "cgevent_fg" } else { "cgevent" }, "verified": false, "effect": "unverifiable"
                })),
                Err(e) => ToolResult::error(format!("Wheel scroll failed: {e}")),
            };
        }

        pre_scroll_windows.clear();
        if let Err(refusal) = gate.admit(keyboard_fallback_action()).await {
            return refusal;
        }

        // The browser can leave the front while the gate runs.
        if chromium_browser && !wheel_reaches_window_in(pid, window_id, &mut pre_scroll_windows) {
            return chromium_scroll_refusal();
        }

        // Match press_key's exact-window transport before any focus write or
        // key post. If the addressed window cannot be made key, refuse.
        let fg = delivery_mode.is_foreground();
        let key_scope = match super::acquire_key_scope(pid, window_id, fg).await {
            Ok(scope) => scope,
            Err(refusal) => return refusal,
        };
        if key_scope.is_some() {
            pre_scroll_windows.clear();
        }
        // Making the window key pauses for the app to settle, and the browser
        // can leave the front meanwhile. Hand the key window back off the runtime.
        if chromium_browser && !wheel_reaches_window_in(pid, window_id, &mut pre_scroll_windows) {
            let _ = spawn_blocking(move || drop(key_scope)).await;
            return chromium_scroll_refusal();
        }

        // Scroll keys in a search box can open autocomplete windows, and
        // focusing the element can activate the app, so both run guarded.
        let (result, changes) = run_guarded(
            Some(pid),
            KEY_FOCUS.prior(),
            "scroll.CGEvent",
            &mut pre_scroll_windows,
            move || {
                // Hands the keyboard back when the worker ends.
                let scope = key_scope;
                if let Some(guard) = pre_focus_guard {
                    if !crate::input::ax_actions::is_element_focused(pid, guard.as_ptr()) {
                        let wait = AxWait::arm(pid, &[AxSignal::FocusedElement]);
                        let _ = crate::input::ax_actions::focus_element(guard.as_ptr());
                        wait.until_held(SCROLL_PRE_FOCUS_SETTLE, SCROLL_PRE_FOCUS_SETTLE, || {
                            crate::input::ax_actions::is_element_focused(pid, guard.as_ptr())
                        });
                    }
                    Dispatch::current().admit()?;
                }
                if let Some(wid) = window_id.filter(|_| !fg) {
                    send_background_scroll_keystrokes(pid, wid, key, amount)?;
                } else {
                    for sent in 0..amount {
                        if sent != 0 {
                            std::thread::sleep(SCROLL_KEY_INTERVAL);
                        }
                        crate::input::keyboard::press_key(pid, key, &[])?;
                    }
                }
                // A borrowed key window must consume the last key before Drop
                // hands the keyboard back to its sibling.
                if amount != 0 && scope.as_ref().is_some_and(|scope| scope.posted_records()) {
                    std::thread::sleep(SCROLL_KEY_INTERVAL);
                }
                Ok(())
            },
        )
        .await;

        match result {
            Ok(()) => changes.result(
                format!(
                    "✅ Sent {direction} scroll by {by} × {amount} via keystroke \
                 (background; not driver-verified — confirm via screenshot)."
                ),
                serde_json::json!({ "path": "key_events", "verified": false }),
            ),
            Err(e) => ToolResult::error(format!("Scroll failed: {e}")),
        }
    }
}

/// Whether a wheel event posted to `pid` reaches window `window_id`: the app
/// is frontmost and the window is its frontmost visible window (Chromium drops
/// wheel events for every other window). Without a window, the app's front.
/// Reuses or lazily populates `windows` when a WindowServer snapshot is needed.
fn wheel_reaches_window_in(
    pid: i32,
    window_id: Option<u32>,
    windows: &mut crate::windows::OnScreenWindows,
) -> bool {
    let frontmost = crate::apps::frontmost_pid();
    let Some(window_id) = window_id else {
        return frontmost == Some(pid);
    };
    if frontmost.is_none() {
        return false;
    }
    target_is_frontmost_in_descriptions(
        windows.get_or_capture(),
        window_id,
        frontmost,
        crate::cursor::overlay::is_overlay_window,
    )
}

/// Same frontmost-visible check as `cursor::overlay::target_is_frontmost_visible_window`,
/// evaluated directly over a front-to-back on-screen [`crate::windows::WindowDescription`]
/// slice (smaller index is frontmost) without building z-index maps or sorting.
fn target_is_frontmost_in_descriptions(
    windows: &[crate::windows::WindowDescription],
    target_wid: u32,
    frontmost_pid: Option<i32>,
    is_overlay: impl Fn(u32) -> bool,
) -> bool {
    let Some((target_pos, target)) = windows
        .iter()
        .enumerate()
        .find(|(_, window)| window.window_id == target_wid && !is_overlay(window.window_id))
    else {
        return false;
    };
    if !target.is_on_screen
        || target.layer != 0
        || frontmost_pid != Some(target.pid)
        || target.bounds.width <= 1.0
        || target.bounds.height <= 1.0
    {
        return false;
    }
    !windows[..target_pos].iter().any(|window| {
        if !window.is_on_screen || window.layer != 0 || is_overlay(window.window_id) {
            return false;
        }
        if window.pid != target.pid {
            crate::windows::overlap_area(&window.bounds, &target.bounds) > 0.0
        } else {
            window.bounds.width > 1.0 && window.bounds.height > 1.0
        }
    })
}

/// How long a page may take to scroll an element into view.
const SCROLL_TO_VISIBLE_SETTLE: std::time::Duration = std::time::Duration::from_millis(40);
const SCROLL_TO_VISIBLE_POLL: std::time::Duration = std::time::Duration::from_millis(5);

/// Where an element that a scroll moved away from `before` came to rest: the
/// same on two reads in a row. `None` when it did not move, or still moves
/// after [`SCROLL_TO_VISIBLE_SETTLE`]. A scroll moves no window and sends no
/// notice, so only reads show it.
fn settled_move<T: PartialEq + Copy>(
    before: Option<T>,
    mut read: impl FnMut() -> Option<T>,
) -> Option<T> {
    let mut last = before;
    poll_until(SCROLL_TO_VISIBLE_SETTLE, SCROLL_TO_VISIBLE_POLL, || {
        came_to_rest(before, &mut last, read())
    })
}

/// One step of [`settled_move`]: `now`, when it is away from `before` and what
/// the read before it said.
fn came_to_rest<T: PartialEq + Copy>(
    before: Option<T>,
    last: &mut Option<T>,
    now: Option<T>,
) -> Option<T> {
    let previous = std::mem::replace(last, now);
    now.filter(|_| now != before && now == previous)
}

/// Longest a scroll bar button may take to move its scroll bar.
const SCROLL_STEP_SETTLE: std::time::Duration = std::time::Duration::from_millis(30);

unsafe fn scroll_native_text_area(
    pid: i32,
    element: AXUIElementRef,
    direction: &str,
    by: &str,
    amount: usize,
) -> bool {
    if copy_string_attr(element, "AXRole").as_deref() != Some("AXTextArea") {
        return false;
    }
    let Some(scroll_area) = copy_element_attr(element, "AXParent") else {
        return false;
    };
    if copy_string_attr(*scroll_area, "AXRole").as_deref() != Some("AXScrollArea") {
        return false;
    }
    let mut buttons = Vec::new();
    collect_ax_buttons(*scroll_area, 0, &mut buttons);

    let reverse = direction == "up";
    let base = if by == "page" && buttons.len() >= 4 {
        2
    } else {
        0
    };
    let index = base + usize::from(reverse);
    let Some(target) = buttons.get(index) else {
        return false;
    };
    let mut step: Option<AxWait> = None;
    for sent in 0..amount.max(1) {
        // The scroll bar's value moves with each press.
        if let Some(step) = step.replace(AxWait::arm(pid, &[AxSignal::Value])) {
            step.arrived(SCROLL_STEP_SETTLE);
        }
        if perform_action(**target, "AXPress") != kAXErrorSuccess {
            return sent != 0;
        }
    }
    true
}

/// The first four buttons under `element`.
unsafe fn collect_ax_buttons(element: AXUIElementRef, depth: usize, buttons: &mut Vec<Ax>) {
    if depth >= 4 {
        return;
    }
    for child in copy_children(element) {
        if buttons.len() >= 4 {
            return;
        }
        if copy_string_attr(*child, "AXRole").as_deref() == Some("AXButton") {
            buttons.push(child);
        } else {
            collect_ax_buttons(*child, depth + 1, buttons);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::sync::Arc;

    #[test]
    fn a_scrolled_element_is_read_where_it_rests_and_an_unmoved_one_is_not_a_move() {
        let run = |before, reads: &[Option<i32>]| {
            let mut last = before;
            reads
                .iter()
                .position(|now| came_to_rest(before, &mut last, *now).is_some())
        };
        let moves = [Some(0), Some(0), Some(5), Some(9), Some(9)];
        assert_eq!(run(Some(0), &moves), Some(4));
        assert_eq!(run(Some(0), &moves[..4]), None, "still moving");
        assert_eq!(run(Some(0), &[Some(0); 9]), None, "never moved");
        assert_eq!(run(Some(0), &[None; 9]), None, "unreadable");
        assert_eq!(run(Some(0), &[Some(9), None, Some(9)]), None);
        assert_eq!(run(None, &[Some(9), Some(9)]), Some(1));
    }

    #[test]
    fn keyboard_fallback_matches_the_window_scoped_keyboard_route() {
        use cua_driver_core::background_input::{
            decide_background_input, BackgroundAction, BackgroundInputDecision,
            BackgroundTargetFacts, ElementAncestry, ExactWindowTarget, WindowServerOwnership,
        };
        let target = ExactWindowTarget {
            pid: 42,
            window_id: 700,
        };
        let facts = BackgroundTargetFacts {
            window_server: WindowServerOwnership::SamePid,
            ax_window_present: true,
            target_minimized: Some(false),
            app_hidden: Some(false),
            competing_keyboard_destinations: 1,
            element: ElementAncestry::NotAddressed,
            screen_locked: false,
            locked_on_screen_siblings: None,
            app_unresponsive: false,
        };
        let decision = decide_background_input(target, &facts, keyboard_fallback_action());
        if crate::input::skylight::is_focus_without_raise_available() {
            assert!(
                decision.is_execute(),
                "exact-window scrolling was refused: {decision:?}"
            );
        } else {
            let BackgroundInputDecision::Refuse(refusal) = decision else {
                panic!("without the key-window transport, a competing window must refuse");
            };
            assert_eq!(refusal.code, "same_pid_keyboard_ambiguity");
        }
        assert!(matches!(
            decide_background_input(target, &facts, BackgroundAction::GenericKey),
            BackgroundInputDecision::Refuse(refusal)
                if refusal.code == "same_pid_keyboard_ambiguity"
        ));
    }

    #[test]
    fn keyboard_fallback_action_preserves_other_exact_target_refusals() {
        use cua_driver_core::background_input::{
            decide_background_input, refusal_codes, BackgroundAction, BackgroundInputDecision,
            BackgroundTargetFacts, ElementAncestry, ExactWindowTarget, WindowServerOwnership,
        };
        assert_eq!(
            keyboard_fallback_action(),
            super::super::window_keyboard_action(BackgroundAction::GenericKey)
        );
        let target = ExactWindowTarget {
            pid: 42,
            window_id: 700,
        };
        let with_sibling_popup = BackgroundTargetFacts {
            window_server: WindowServerOwnership::SamePid,
            ax_window_present: true,
            target_minimized: Some(false),
            app_hidden: Some(false),
            competing_keyboard_destinations: 1,
            element: ElementAncestry::NotAddressed,
            screen_locked: false,
            locked_on_screen_siblings: None,
            app_unresponsive: false,
        };
        assert!(decide_background_input(
            target,
            &with_sibling_popup,
            BackgroundAction::ExactWindowKeys
        )
        .is_execute());
        assert!(matches!(
            decide_background_input(target, &with_sibling_popup, BackgroundAction::GenericKey),
            BackgroundInputDecision::Refuse(refusal)
                if refusal.code == refusal_codes::SAME_PID_KEYBOARD_AMBIGUITY
        ));

        let blocked_cases = [
            (
                "missing window",
                BackgroundTargetFacts {
                    window_server: WindowServerOwnership::NotFound,
                    ..with_sibling_popup.clone()
                },
                refusal_codes::WINDOW_NOT_FOUND,
            ),
            (
                "foreign owner",
                BackgroundTargetFacts {
                    window_server: WindowServerOwnership::ForeignPid { owner_pid: 99 },
                    ..with_sibling_popup.clone()
                },
                refusal_codes::OWNER_PID_MISMATCH,
            ),
            (
                "screen locked",
                BackgroundTargetFacts {
                    screen_locked: true,
                    ..with_sibling_popup.clone()
                },
                refusal_codes::SCREEN_LOCKED,
            ),
            (
                "app unresponsive",
                BackgroundTargetFacts {
                    app_unresponsive: true,
                    ..with_sibling_popup.clone()
                },
                refusal_codes::APP_UNRESPONSIVE,
            ),
            (
                "off-space or unresolved",
                BackgroundTargetFacts {
                    ax_window_present: false,
                    ..with_sibling_popup.clone()
                },
                refusal_codes::OFF_SPACE_OR_AX_UNRESOLVED,
            ),
            (
                "minimized window",
                BackgroundTargetFacts {
                    target_minimized: Some(true),
                    ..with_sibling_popup.clone()
                },
                refusal_codes::MINIMIZED_OR_HIDDEN,
            ),
            (
                "unknown minimized state",
                BackgroundTargetFacts {
                    target_minimized: None,
                    ..with_sibling_popup.clone()
                },
                refusal_codes::MINIMIZED_OR_HIDDEN,
            ),
            (
                "hidden app",
                BackgroundTargetFacts {
                    app_hidden: Some(true),
                    ..with_sibling_popup.clone()
                },
                refusal_codes::MINIMIZED_OR_HIDDEN,
            ),
            (
                "unknown hidden state",
                BackgroundTargetFacts {
                    app_hidden: None,
                    ..with_sibling_popup.clone()
                },
                refusal_codes::MINIMIZED_OR_HIDDEN,
            ),
            (
                "element outside target window",
                BackgroundTargetFacts {
                    element: ElementAncestry::OutsideTargetWindow,
                    ..with_sibling_popup.clone()
                },
                refusal_codes::ELEMENT_OUTSIDE_TARGET_WINDOW,
            ),
            (
                "element ancestry unproven",
                BackgroundTargetFacts {
                    element: ElementAncestry::Unproven,
                    ..with_sibling_popup.clone()
                },
                refusal_codes::ELEMENT_OUTSIDE_TARGET_WINDOW,
            ),
            (
                "semantic-only popup menu element",
                BackgroundTargetFacts {
                    element: ElementAncestry::ProvenSemanticOnly,
                    ..with_sibling_popup
                },
                refusal_codes::ELEMENT_OUTSIDE_TARGET_WINDOW,
            ),
        ];
        for (label, facts, expected_code) in blocked_cases {
            let decision =
                decide_background_input(target, &facts, BackgroundAction::ExactWindowKeys);
            match decision {
                BackgroundInputDecision::Refuse(refusal) => {
                    assert_eq!(refusal.code, expected_code, "{label}");
                }
                BackgroundInputDecision::Execute { .. } => {
                    panic!("{label} must stay refused under ExactWindowKeys");
                }
            }
        }
    }

    #[test]
    fn exact_window_key_confirmation_handles_sheets_siblings_and_unfocusable_panels() {
        use crate::ax::exact_target::AxWindowId;
        use crate::input::skylight::{prime_exact_window_key, KeyFocus, KeyPrime};
        use std::cell::Cell;

        let sheet_focus = KeyFocus {
            window: Some(AxWindowId::sheet(102, 91)),
            element_window: Some(102),
        };
        // A focused attached sheet confirms both the sheet itself and its
        // parent window, matching `press_key` / `skylight` keyboard routing.
        for target in [102, 91] {
            assert_eq!(
                prime_exact_window_key(
                    target,
                    || sheet_focus,
                    || panic!("record"),
                    || panic!("ax")
                ),
                Ok(KeyPrime::AlreadyKey),
                "target {target}"
            );
        }
        // An unrelated sibling window is refused while the sheet keeps focus.
        let sibling = prime_exact_window_key(200, || sheet_focus, || true, || true);
        assert!(sibling.unwrap_err().contains("no keys were sent"));

        // A nested sheet confirms itself and still refuses an unrelated sibling.
        let nested_focus = KeyFocus {
            window: Some(AxWindowId::nested_sheet(110, 102, 91)),
            element_window: Some(110),
        };
        assert_eq!(
            prime_exact_window_key(110, || nested_focus, || panic!("record"), || panic!("ax")),
            Ok(KeyPrime::AlreadyKey)
        );
        assert!(
            prime_exact_window_key(200, || nested_focus, || true, || true)
                .unwrap_err()
                .contains("no keys were sent")
        );

        // An unfocused/closed sheet is refused when only its parent is focused.
        let parent_focus = KeyFocus {
            window: Some(AxWindowId::window(91)),
            element_window: Some(91),
        };
        assert!(
            prime_exact_window_key(102, || parent_focus, || true, || true)
                .unwrap_err()
                .contains("no keys were sent")
        );

        // An unfocusable panel (or unreadable focus) is refused even when
        // priming calls report success, so no scroll keys can be posted.
        assert!(
            prime_exact_window_key(300, || parent_focus, || true, || true)
                .unwrap_err()
                .contains("no keys were sent")
        );
        let unknown_focus = KeyFocus {
            window: None,
            element_window: None,
        };
        assert!(
            prime_exact_window_key(300, || unknown_focus, || true, || true)
                .unwrap_err()
                .contains("no keys were sent")
        );

        // A target window initially behind a sibling popup succeeds once
        // key-window records move focus onto the target.
        let live_focus = Cell::new(KeyFocus {
            window: Some(AxWindowId::window(105)),
            element_window: Some(105),
        });
        assert_eq!(
            prime_exact_window_key(
                91,
                || live_focus.get(),
                || {
                    live_focus.set(parent_focus);
                    true
                },
                || panic!("ax"),
            ),
            Ok(KeyPrime::KeyRecords)
        );

        // Pid-only calls without a window_id hold no key scope.
        assert!(super::super::key_scope(42, None).unwrap().is_none());
    }

    #[test]
    fn dispatch_scroll_keystrokes_stops_when_target_is_lost_or_panel_closes() {
        let mut sent = 0usize;
        let mut pauses = 0usize;
        dispatch_scroll_keystrokes(
            3,
            || {
                sent += 1;
                Ok(true)
            },
            || pauses += 1,
            scroll_panel_closed_message,
        )
        .unwrap();
        assert_eq!((sent, pauses), (3, 2));
        dispatch_scroll_keystrokes(
            1,
            || Ok(true),
            || panic!("no trailing pause"),
            scroll_panel_closed_message,
        )
        .unwrap();

        // Guard rejects before the first key: nothing sent, no pause.
        let mut attempts = 0usize;
        let mut pauses = 0usize;
        let error = dispatch_scroll_keystrokes(
            3,
            || {
                attempts += 1;
                Ok(false)
            },
            || pauses += 1,
            scroll_panel_closed_message,
        )
        .unwrap_err();
        assert_eq!((attempts, pauses), (1, 0));
        assert!(error.to_string().contains("nothing was sent"), "{error}");

        // Guard rejects on the third of five keys: stops immediately after two.
        let mut attempts = 0usize;
        let mut pauses = 0usize;
        let error = dispatch_scroll_keystrokes(
            5,
            || {
                attempts += 1;
                Ok(attempts <= 2)
            },
            || pauses += 1,
            |done, total| scroll_focus_lost_message(42, 700, done, total),
        )
        .unwrap_err();
        assert_eq!((attempts, pauses), (3, 2));
        let text = error.to_string();
        assert!(text.contains("2 of 5"), "{text}");
        assert!(text.contains("window 700"), "{text}");
        assert!(text.contains("pid 42"), "{text}");

        // A send error propagates immediately without pausing or retrying.
        let mut attempts = 0usize;
        let mut pauses = 0usize;
        let error = dispatch_scroll_keystrokes(
            4,
            || {
                attempts += 1;
                anyhow::bail!("interrupted")
            },
            || pauses += 1,
            scroll_panel_closed_message,
        )
        .unwrap_err();
        assert_eq!((attempts, pauses), (1, 0));
        assert!(error.to_string().contains("interrupted"), "{error}");
    }

    #[test]
    fn scroll_stop_messages_distinguish_before_first_key_and_mid_scroll() {
        assert!(scroll_panel_closed_message(0, 3).contains("nothing was sent"));
        assert!(scroll_panel_closed_message(2, 5).contains("2 of 5"));
        let before = scroll_focus_lost_message(42, 700, 0, 3);
        assert!(before.contains("nothing was sent"), "{before}");
        assert!(before.contains("window 700"), "{before}");
        let mid = scroll_focus_lost_message(42, 700, 2, 5);
        assert!(mid.contains("2 of 5"), "{mid}");
        assert!(mid.contains("pid 42"), "{mid}");
    }

    #[test]
    fn chromium_refusal_names_the_routes_that_work() {
        let refusal = chromium_scroll_refusal();
        assert_eq!(refusal.is_error, Some(true));
        let structured = refusal.structured_content.as_ref().expect("structured");
        assert_eq!(structured["code"], "background_unavailable");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(
            structured["escalation"]["reason"],
            "Electron/Chromium windows drop background wheel events and keystrokes on macOS"
        );
        let text = serde_json::to_string(&refusal).expect("serializes");
        for route in ["bring_to_front", "browser tool (CDP)"] {
            assert!(text.contains(route), "{route} missing: {text}");
        }
    }

    #[test]
    fn element_wheel_point_is_the_center_of_an_element_inside_the_window() {
        assert_eq!(
            element_wheel_point([100.0, 100.0, 200.0, 100.0], Some([0.0, 0.0, 800.0, 600.0])),
            (200.0, 150.0)
        );
    }

    #[test]
    fn element_wheel_point_stays_inside_a_window_shorter_than_the_element() {
        assert_eq!(
            element_wheel_point([0.0, 50.0, 800.0, 3000.0], Some([0.0, 0.0, 800.0, 600.0])),
            (400.0, 325.0)
        );
    }

    #[test]
    fn element_wheel_point_uses_the_visible_part_of_an_element_above_the_window() {
        assert_eq!(
            element_wheel_point(
                [100.0, -400.0, 200.0, 600.0],
                Some([0.0, 100.0, 800.0, 600.0])
            ),
            (200.0, 150.0)
        );
    }

    #[test]
    fn element_wheel_point_falls_back_to_the_element_center_outside_the_window() {
        assert_eq!(
            element_wheel_point([0.0, 900.0, 200.0, 100.0], Some([0.0, 0.0, 800.0, 600.0])),
            (100.0, 950.0)
        );
    }

    #[test]
    fn element_wheel_point_is_the_element_center_without_window_bounds() {
        assert_eq!(
            element_wheel_point([0.0, 50.0, 800.0, 3000.0], None),
            (400.0, 1550.0)
        );
    }

    #[tokio::test]
    async fn desktop_scroll_refuses_before_get_desktop_state_without_reading_display_scale() {
        use cua_driver_core::authorization::PermissionMode;
        use cua_driver_core::element_token::SESSION_SCOPED_SNAPSHOTS;
        use cua_driver_core::observations::NATIVE_WINDOW_PIXELS_ARG;
        use cua_driver_core::session::{
            end_sessions_for_owner, forget_ended_sessions_with_prefix, SessionEndReason,
        };
        use cua_driver_core::session_authorization::{
            SessionAuthorizationRegistry, SessionModeCeiling,
        };
        use cua_driver_core::tool::{ToolRegistry, TrustedInvocationEvidence};
        use serde_json::json;
        use std::time::Duration;

        // Direct helper check without _session_id and without a recorded capture
        // must fail closed without touching the display-scale callback.
        let missing_session = resolve_desktop_scroll_point(
            &cua_driver_core::call::Call::parse(&json!({"scope": "desktop", "x": 1000, "y": 800})),
            1000.0,
            800.0,
            || panic!("must not query display scale when refused"),
        )
        .unwrap_err();
        assert_eq!(missing_session.is_error, Some(true));
        let body = missing_session.structured_content.unwrap();
        assert_eq!(body["code"], "screenshot_context_missing");
        assert_eq!(body["reason"], "session_missing");

        let direct_sid = format!("macos-scroll-direct-{}", std::process::id());
        let state = Arc::new(ToolState::new(false, true, None));
        let tool = state.tool(cua_driver_core::os_backend::Operation::Scroll);
        let direct_refusal = tool
            .invoke(json!({
                "_session_id": direct_sid,
                "scope": "desktop",
                "x": 1000,
                "y": 800,
                "direction": "down",
                "by": "line",
                "amount": 3,
                "delivery_mode": "foreground",
            }))
            .await;
        assert_eq!(direct_refusal.is_error, Some(true));
        let body = direct_refusal.structured_content.unwrap();
        assert_eq!(body["code"], "screenshot_context_missing");
        assert_eq!(body["reason"], "desktop_never_read");
        assert_eq!(body["pid"], Value::Null);
        assert_eq!(body["window_id"], Value::Null);
        assert_eq!(body["hint"], SESSION_SCOPED_SNAPSHOTS);

        // Through ToolRegistry: scope:"desktop", typed desktop target, forged
        // internal markers, and coordinate_space all refuse before get_desktop_state.
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(
            state.tool(cua_driver_core::os_backend::Operation::Scroll),
        ));
        let ceiling = SessionModeCeiling::for_trusted_sessions(
            [PermissionMode::Unrestricted],
            true,
            Duration::from_secs(60),
            Duration::from_secs(30),
        )
        .unwrap();
        let context = SessionAuthorizationRegistry::with_ceiling(ceiling)
            .compatibility_context(PermissionMode::Unrestricted, None)
            .unwrap();
        let prefix = format!("__cua_runtime_{}:", context.runtime_scope_key());

        let call = |mut args: Value| {
            let registry = &registry;
            let context = context.clone();
            async move {
                args["_transport_session_id"] = json!("t-macos-scroll-refuse");
                let evidence = TrustedInvocationEvidence::extract_from_adapter_args(&mut args);
                registry
                    .invoke_with_context_and_evidence("scroll", args, context, evidence)
                    .await
            }
        };

        for args in [
            json!({
                "session": "fresh",
                "scope": "desktop",
                "x": 1000,
                "y": 800,
                "direction": "down",
                "delivery_mode": "foreground",
            }),
            json!({
                "session": "fresh",
                "target": {"kind": "desktop", "display_id": "primary"},
                "x": 1000,
                "y": 800,
                "direction": "down",
                "delivery_mode": "foreground",
            }),
            json!({
                "session": "fresh",
                "scope": "desktop",
                "x": 1000,
                "y": 800,
                "direction": "down",
                "coordinate_space": {"width": 1512, "height": 982},
            }),
            json!({
                "session": "fresh",
                "scope": "desktop",
                "x": 1000,
                "y": 800,
                "direction": "down",
                "_desktop_capture_state": "mapped",
                NATIVE_WINDOW_PIXELS_ARG: true,
            }),
        ] {
            let res = call(args.clone()).await;
            assert_eq!(res.is_error, Some(true), "{args}");
            let body = res.structured_content.expect("structured refusal");
            assert_eq!(body["code"], "screenshot_context_missing", "{args}: {body}");
            assert_eq!(body["reason"], "desktop_never_read", "{args}: {body}");
        }

        // Earlier boundary validations still take precedence.
        let bg = call(json!({
            "session": "fresh",
            "scope": "desktop",
            "x": 1000,
            "y": 800,
            "direction": "down",
            "delivery_mode": "background",
        }))
        .await;
        assert_eq!(bg.is_error, Some(true));
        assert_eq!(
            bg.structured_content.unwrap()["code"],
            "background_unavailable"
        );

        let missing_xy = call(json!({
            "session": "fresh",
            "scope": "desktop",
            "direction": "down",
            "delivery_mode": "foreground",
        }))
        .await;
        assert_eq!(missing_xy.is_error, Some(true));
        assert_ne!(
            missing_xy
                .structured_content
                .as_ref()
                .and_then(|v| v.get("code"))
                .and_then(Value::as_str),
            Some("screenshot_context_missing")
        );

        let _ = end_sessions_for_owner(
            &context.runtime_session_key("t-macos-scroll-refuse"),
            SessionEndReason::ProcessExit,
        );
        forget_ended_sessions_with_prefix(&prefix);
    }

    #[tokio::test]
    async fn desktop_scroll_coordinates_follow_get_desktop_state_coordinate_space_and_sessions() {
        use cua_driver_core::authorization::PermissionMode;
        use cua_driver_core::session::{
            end_sessions_for_owner, evict_idle_with_prefix, forget_ended_sessions_with_prefix,
            SessionEndReason,
        };
        use cua_driver_core::session_authorization::{
            SessionAuthorizationRegistry, SessionModeCeiling,
        };
        use cua_driver_core::tool::{ToolRegistry, TrustedInvocationEvidence};
        use serde_json::json;
        use std::sync::Mutex as StdMutex;
        use std::time::Duration;

        struct StubDesktopState {
            def: ToolDef,
            next: Arc<StdMutex<Result<Value, String>>>,
        }
        #[async_trait]
        impl Tool for StubDesktopState {
            fn def(&self) -> &ToolDef {
                &self.def
            }
            async fn invoke(&self, args: Value) -> ToolResult {
                if args["metadata_only"] == "display" {
                    return ToolResult::text("ok").with_structured(json!({
                        "width": 1512, "height": 982, "scale_factor": 2.0
                    }));
                }
                match self.next.lock().unwrap().clone() {
                    Ok(structured) => ToolResult::text("ok").with_structured(structured),
                    Err(msg) => ToolResult::error(msg),
                }
            }
        }

        struct StubRead {
            def: ToolDef,
            structured: Value,
        }
        #[async_trait]
        impl Tool for StubRead {
            fn def(&self) -> &ToolDef {
                &self.def
            }
            async fn invoke(&self, _args: Value) -> ToolResult {
                ToolResult::text("ok").with_structured(self.structured.clone())
            }
        }

        struct StubDesktopScroll {
            def: ToolDef,
            scale_factor: f64,
            last_point: Arc<StdMutex<Option<(f64, f64)>>>,
        }
        #[async_trait]
        impl Tool for StubDesktopScroll {
            fn def(&self) -> &ToolDef {
                &self.def
            }
            async fn invoke(&self, args: Value) -> ToolResult {
                let x = args["x"].as_f64().unwrap();
                let y = args["y"].as_f64().unwrap();
                let scale = self.scale_factor;
                let point = match resolve_desktop_scroll_point(
                    &cua_driver_core::call::Call::parse(&args),
                    x,
                    y,
                    || scale,
                ) {
                    Ok(point) => point,
                    Err(refusal) => return refusal,
                };
                *self.last_point.lock().unwrap() = Some(point);
                ToolResult::text("ok")
            }
        }

        let approx = |actual: (f64, f64), expected: (f64, f64)| {
            assert!(
                (actual.0 - expected.0).abs() < 1e-6 && (actual.1 - expected.1).abs() < 1e-6,
                "actual={actual:?}, expected={expected:?}"
            );
        };

        let next_desktop = Arc::new(StdMutex::new(Err::<Value, String>("timeout".into())));
        let last_point = Arc::new(StdMutex::new(None));
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(StubDesktopState {
            def: ToolDef {
                name: "get_desktop_state".into(),
                description: "stub desktop".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": { "session": { "type": "string" }, "metadata_only": {"type":"string"} },
                }),
                read_only: true,
                destructive: false,
                idempotent: false,
                open_world: false,
            },
            next: next_desktop.clone(),
        }));
        registry.register(Box::new(StubRead {
            def: ToolDef {
                name: "get_window_state".into(),
                description: "stub window".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "session": { "type": "string" },
                        "pid": { "type": "integer" },
                        "window_id": { "type": "integer" },
                    },
                }),
                read_only: true,
                destructive: false,
                idempotent: false,
                open_world: false,
            },
            structured: json!({
                "pid": 10,
                "window_id": 20,
                "screenshot_width": 1280,
                "screenshot_height": 737,
            }),
        }));
        registry.register(Box::new(StubDesktopScroll {
            def: cua_driver_core::os_backend::Operation::Scroll
                .definition(cua_driver_contract::Platform::Macos),
            scale_factor: 2.0,
            last_point: last_point.clone(),
        }));
        registry.register_session_tools();

        let ceiling = SessionModeCeiling::for_trusted_sessions(
            [PermissionMode::Unrestricted],
            true,
            Duration::from_secs(60),
            Duration::from_secs(30),
        )
        .unwrap();
        let context = SessionAuthorizationRegistry::with_ceiling(ceiling)
            .compatibility_context(PermissionMode::Unrestricted, None)
            .unwrap();
        let prefix = format!("__cua_runtime_{}:", context.runtime_scope_key());

        let call = |transport: &str, tool: &str, mut args: Value| {
            let registry = &registry;
            let context = context.clone();
            let transport = transport.to_owned();
            let tool = tool.to_owned();
            async move {
                args["_transport_session_id"] = json!(transport);
                let evidence = TrustedInvocationEvidence::extract_from_adapter_args(&mut args);
                registry
                    .invoke_with_context_and_evidence(&tool, args, context, evidence)
                    .await
            }
        };

        let retina_shot = |w: u32, h: u32, capped: bool| {
            let mut s = json!({
                "platform": "macos",
                "display": "primary",
                "screenshot_width": w,
                "screenshot_height": h,
                "screen_width": 1512,
                "screen_height": 982,
                "scale_factor": 2.0,
                "screenshot_mime_type": "image/png",
            });
            if capped {
                s["screenshot_original_width"] = json!(3024);
                s["screenshot_original_height"] = json!(1964);
            }
            s
        };

        let scroll_args = |session: &str, x: f64, y: f64| {
            json!({
                "session": session,
                "scope": "desktop",
                "x": x,
                "y": y,
                "direction": "down",
                "by": "line",
                "amount": 3,
                "delivery_mode": "foreground",
            })
        };

        // 1. A window observation, display metadata and a failed desktop
        // capture leave the session without a desktop screenshot.
        let r = call("t-a", "scroll", scroll_args("alpha", 1000.0, 800.0)).await;
        assert_eq!(r.is_error, Some(true));
        assert_eq!(
            r.structured_content.unwrap()["code"],
            "screenshot_context_missing"
        );
        let _ = call(
            "t-a",
            "get_window_state",
            json!({"session": "alpha", "pid": 10, "window_id": 20}),
        )
        .await;
        let _ = call(
            "t-a",
            "get_desktop_state",
            json!({"session": "alpha", "metadata_only": "display"}),
        )
        .await;
        let failed = call("t-a", "get_desktop_state", json!({"session": "alpha"})).await;
        assert_eq!(failed.is_error, Some(true));
        let r = call("t-a", "scroll", scroll_args("alpha", 1000.0, 800.0)).await;
        assert_eq!(r.is_error, Some(true));
        assert!(last_point.lock().unwrap().is_none());

        // 2. 1280x831 capped capture on 1512x982 @ 2x (native 3024x1964).
        *next_desktop.lock().unwrap() = Ok(retina_shot(1280, 831, true));
        assert_ne!(
            call("t-a", "get_desktop_state", json!({"session": "alpha"}))
                .await
                .is_error,
            Some(true)
        );
        assert_ne!(
            call("t-a", "scroll", scroll_args("alpha", 1000.0, 800.0))
                .await
                .is_error,
            Some(true)
        );
        approx(
            last_point.lock().unwrap().take().unwrap(),
            (1000.0 * 1512.0 / 1280.0, 800.0 * 982.0 / 831.0),
        );

        // 3. 800x520 capped capture updates the scale; window/screen reads and a
        // failed get_desktop_state leave it unchanged.
        *next_desktop.lock().unwrap() = Ok(retina_shot(800, 520, true));
        let _ = call("t-a", "get_desktop_state", json!({"session": "alpha"})).await;
        let _ = call(
            "t-a",
            "get_window_state",
            json!({"session": "alpha", "pid": 10, "window_id": 20}),
        )
        .await;
        let _ = call(
            "t-a",
            "get_desktop_state",
            json!({"session": "alpha", "metadata_only": "display"}),
        )
        .await;
        *next_desktop.lock().unwrap() = Err("timed out".into());
        assert_eq!(
            call("t-a", "get_desktop_state", json!({"session": "alpha"}))
                .await
                .is_error,
            Some(true)
        );
        let _ = call("t-a", "scroll", scroll_args("alpha", 1000.0, 800.0)).await;
        approx(
            last_point.lock().unwrap().take().unwrap(),
            (1000.0 * 1512.0 / 800.0, 800.0 * 982.0 / 520.0),
        );

        // 4. 1512x982 capped capture maps 1:1 into logical points.
        *next_desktop.lock().unwrap() = Ok(retina_shot(1512, 982, true));
        let _ = call("t-a", "get_desktop_state", json!({"session": "alpha"})).await;
        let _ = call("t-a", "scroll", scroll_args("alpha", 1000.0, 800.0)).await;
        approx(last_point.lock().unwrap().take().unwrap(), (1000.0, 800.0));

        // 5. Uncapped 3024x1964 capture (max_image_dimension: 0) maps native pixels
        // by 1 / scale_factor without refusing.
        *next_desktop.lock().unwrap() = Ok(retina_shot(3024, 1964, false));
        let _ = call("t-a", "get_desktop_state", json!({"session": "alpha"})).await;
        let _ = call("t-a", "scroll", scroll_args("alpha", 1000.0, 800.0)).await;
        approx(last_point.lock().unwrap().take().unwrap(), (500.0, 400.0));

        // 6. coordinate_space composes with desktop_capture_scale: passing the
        // logical grid (1512x982) stays invariant across capped and uncapped sizes,
        // and a host-halved preview (640x415.5) of 1280x831 lands identically.
        for shot in [
            retina_shot(1280, 831, true),
            retina_shot(800, 520, true),
            retina_shot(3024, 1964, false),
        ] {
            *next_desktop.lock().unwrap() = Ok(shot);
            let _ = call("t-a", "get_desktop_state", json!({"session": "alpha"})).await;
            let mut args = scroll_args("alpha", 500.0, 400.0);
            args["coordinate_space"] = json!({"width": 1512, "height": 982});
            assert_ne!(call("t-a", "scroll", args).await.is_error, Some(true));
            approx(last_point.lock().unwrap().take().unwrap(), (500.0, 400.0));
        }

        *next_desktop.lock().unwrap() = Ok(retina_shot(1280, 831, true));
        let _ = call("t-a", "get_desktop_state", json!({"session": "alpha"})).await;
        let mut halved = scroll_args("alpha", 500.0, 400.0);
        halved["coordinate_space"] = json!({"width": 640.0, "height": 415.5});
        assert_ne!(call("t-a", "scroll", halved).await.is_error, Some(true));
        approx(
            last_point.lock().unwrap().take().unwrap(),
            (1000.0 * 1512.0 / 1280.0, 800.0 * 982.0 / 831.0),
        );

        // 7. Session isolation: beta is refused until it takes its own capture,
        // and its uncapped capture does not alter alpha's capped scale.
        let r = call("t-b", "scroll", scroll_args("beta", 1000.0, 800.0)).await;
        assert_eq!(r.is_error, Some(true));
        assert_eq!(
            r.structured_content.unwrap()["reason"],
            "desktop_never_read"
        );
        *next_desktop.lock().unwrap() = Ok(retina_shot(3024, 1964, false));
        let _ = call("t-b", "get_desktop_state", json!({"session": "beta"})).await;
        assert_ne!(
            call("t-b", "scroll", scroll_args("beta", 1000.0, 800.0))
                .await
                .is_error,
            Some(true)
        );
        approx(last_point.lock().unwrap().take().unwrap(), (500.0, 400.0));
        assert_ne!(
            call("t-a", "scroll", scroll_args("alpha", 1000.0, 800.0))
                .await
                .is_error,
            Some(true)
        );
        approx(
            last_point.lock().unwrap().take().unwrap(),
            (1000.0 * 1512.0 / 1280.0, 800.0 * 982.0 / 831.0),
        );

        // 8. Ending alpha (and reusing its label) and idle-evicting beta (uncapped)
        // both require a fresh get_desktop_state.
        let _ = call("t-a", "end_session", json!({"session": "alpha"})).await;
        let _ = call("t-a", "start_session", json!({"session": "alpha"})).await;
        let r = call("t-a", "scroll", scroll_args("alpha", 1000.0, 800.0)).await;
        assert_eq!(r.is_error, Some(true));
        assert_eq!(
            r.structured_content.unwrap()["reason"],
            "desktop_never_read"
        );

        let beta_runtime = context.runtime_session_key("beta");
        let evicted = evict_idle_with_prefix(Duration::ZERO, &prefix);
        assert!(evicted.contains(&beta_runtime), "{evicted:?}");
        let r = call("t-b", "scroll", scroll_args("beta", 1000.0, 800.0)).await;
        assert_eq!(r.is_error, Some(true));
        assert_eq!(
            r.structured_content.unwrap()["reason"],
            "desktop_never_read"
        );

        // 9. Trusted in-process native pixels bypass the gate before capture and
        // skip desktop_capture_scale after a capped capture.
        let native_session = format!("scroll-native-{}", std::process::id());
        let res = registry
            .invoke_with_native_window_pixels("scroll", scroll_args(&native_session, 1000.0, 800.0))
            .await;
        assert_ne!(res.is_error, Some(true), "{res:?}");
        approx(last_point.lock().unwrap().take().unwrap(), (500.0, 400.0));
        *next_desktop.lock().unwrap() = Ok(retina_shot(1280, 831, true));
        let _ = registry
            .invoke_with_native_window_pixels(
                "get_desktop_state",
                json!({"session": native_session}),
            )
            .await;
        let res = registry
            .invoke_with_native_window_pixels("scroll", scroll_args(&native_session, 1000.0, 800.0))
            .await;
        assert_ne!(res.is_error, Some(true), "{res:?}");
        approx(last_point.lock().unwrap().take().unwrap(), (500.0, 400.0));
        let _ = registry
            .invoke_with_native_window_pixels("end_session", json!({"session": native_session}))
            .await;

        let _ = end_sessions_for_owner(
            &context.runtime_session_key("t-a"),
            SessionEndReason::ProcessExit,
        );
        let _ = end_sessions_for_owner(
            &context.runtime_session_key("t-b"),
            SessionEndReason::ProcessExit,
        );
        forget_ended_sessions_with_prefix(&prefix);
    }

    #[test]
    fn target_is_frontmost_in_descriptions_matches_overlay_helper_and_reuses_cache() {
        use crate::windows::{WindowBounds, WindowDescription, WindowInfo};

        let make_desc = |id, pid, layer, is_on_screen, x, y, w, h| WindowDescription {
            window_id: id,
            pid,
            app_name: format!("App{id}"),
            title: String::new(),
            bounds: WindowBounds {
                x,
                y,
                width: w,
                height: h,
            },
            layer,
            is_on_screen,
            alpha: 1.0,
        };
        let to_info_layer0 = |descs: &[WindowDescription], overlay_id: u32| -> Vec<WindowInfo> {
            let mut infos: Vec<WindowInfo> = descs
                .iter()
                .filter(|w| w.layer == 0 && w.window_id != overlay_id)
                .map(|w| WindowInfo {
                    window_id: w.window_id,
                    pid: w.pid,
                    app_name: w.app_name.clone(),
                    title: w.title.clone(),
                    bounds: w.bounds.clone(),
                    layer: w.layer,
                    z_index: None,
                    is_on_screen: w.is_on_screen,
                    current_space_id: None,
                    on_current_space: None,
                    space_ids: None,
                    kind: Default::default(),
                })
                .collect();
            let total = infos.len();
            for (pos, info) in infos.iter_mut().enumerate() {
                info.z_index = Some(cua_driver_core::window_target::z_index_from_front_to_back(
                    total, pos,
                ));
            }
            infos
        };

        let overlay_id = 900;
        let cases = [
            (
                "frontmost behind overlay, menu, offscreen, non-overlapping foreign, 1x1 helper",
                vec![
                    make_desc(overlay_id, 1, 0, true, 0.0, 0.0, 500.0, 500.0),
                    make_desc(2, 99, 101, true, 0.0, 0.0, 500.0, 500.0),
                    make_desc(3, 99, 0, false, 0.0, 0.0, 500.0, 500.0),
                    make_desc(4, 99, 0, true, 600.0, 0.0, 200.0, 200.0),
                    make_desc(5, 42, 0, true, 0.0, 0.0, 1.0, 1.0),
                    make_desc(10, 42, 0, true, 0.0, 0.0, 400.0, 300.0),
                    make_desc(11, 42, 0, true, 0.0, 0.0, 400.0, 300.0),
                ],
                10,
                Some(42),
                true,
            ),
            (
                "covered by overlapping foreign layer-0 window",
                vec![
                    make_desc(4, 99, 0, true, 100.0, 100.0, 100.0, 100.0),
                    make_desc(10, 42, 0, true, 0.0, 0.0, 400.0, 300.0),
                ],
                10,
                Some(42),
                false,
            ),
            (
                "behind larger same-pid sibling",
                vec![
                    make_desc(11, 42, 0, true, 600.0, 0.0, 200.0, 200.0),
                    make_desc(10, 42, 0, true, 0.0, 0.0, 400.0, 300.0),
                ],
                10,
                Some(42),
                false,
            ),
            (
                "non-frontmost app",
                vec![make_desc(10, 42, 0, true, 0.0, 0.0, 400.0, 300.0)],
                10,
                Some(99),
                false,
            ),
            (
                "1x1 target itself rejected",
                vec![make_desc(10, 42, 0, true, 0.0, 0.0, 1.0, 1.0)],
                10,
                Some(42),
                false,
            ),
            (
                "target is overlay",
                vec![
                    make_desc(overlay_id, 42, 0, true, 0.0, 0.0, 400.0, 300.0),
                    make_desc(12, 42, 8, true, 0.0, 0.0, 400.0, 300.0),
                ],
                overlay_id,
                Some(42),
                false,
            ),
            (
                "target is non-layer-0",
                vec![make_desc(12, 42, 8, true, 0.0, 0.0, 400.0, 300.0)],
                12,
                Some(42),
                false,
            ),
            (
                "target is missing",
                vec![make_desc(10, 42, 0, true, 0.0, 0.0, 400.0, 300.0)],
                999,
                Some(42),
                false,
            ),
            (
                "no frontmost app",
                vec![make_desc(10, 42, 0, true, 0.0, 0.0, 400.0, 300.0)],
                10,
                None,
                false,
            ),
        ];

        for (label, descs, wid, front, expected) in &cases {
            let infos = to_info_layer0(descs, overlay_id);
            let ref_result = crate::cursor::overlay::target_is_frontmost_visible_window(
                u64::from(*wid),
                *front,
                &infos,
            );
            let got =
                target_is_frontmost_in_descriptions(descs, *wid, *front, |id| id == overlay_id);
            assert_eq!(ref_result, *expected, "{label} (reference)");
            assert_eq!(got, *expected, "{label} (descriptions)");
        }

        // Shared OnScreenWindows captures once and recaptures after clear.
        let mut cache = crate::windows::OnScreenWindows::default();
        let mut captures = 0usize;
        let first = target_is_frontmost_in_descriptions(
            cache.get_or_capture_with(|| {
                captures += 1;
                vec![make_desc(10, 42, 0, true, 0.0, 0.0, 400.0, 300.0)]
            }),
            10,
            Some(42),
            |_| false,
        );
        assert!(first);
        assert!(target_is_frontmost_in_descriptions(
            cache.get_or_capture_with(|| panic!("must reuse scroll snapshot")),
            10,
            Some(42),
            |_| false,
        ));
        assert_eq!(captures, 1);

        cache.clear();
        let after_clear = target_is_frontmost_in_descriptions(
            cache.get_or_capture_with(|| {
                captures += 1;
                vec![
                    make_desc(4, 99, 0, true, 0.0, 0.0, 400.0, 300.0),
                    make_desc(10, 42, 0, true, 0.0, 0.0, 400.0, 300.0),
                ]
            }),
            10,
            Some(42),
            |_| false,
        );
        assert!(!after_clear);
        assert_eq!(captures, 2);
    }
}

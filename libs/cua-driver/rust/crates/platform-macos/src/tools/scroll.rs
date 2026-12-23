// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use core_foundation::base::{CFRelease, CFTypeRef};
use cua_driver_contract::{ScrollBy, ScrollDirection, ScrollInput};
use cua_driver_core::desktop_state::{spawn_blocking, Dispatch};
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_typed_projection,
};
use serde_json::Value;
use std::sync::Arc;

use crate::apps;
use crate::ax::bindings::{
    copy_children, copy_element_attr, copy_string_attr, kAXErrorSuccess, perform_action,
    AXUIElementRef,
};
use crate::focus_guard;
use crate::window_change_detector::WindowChangeDetector;

use super::ToolState;

/// Per-notch pixel step for the wheel path. `page` rolls a screenful-ish chunk,
/// `line` a few text lines — tuned to feel like a real wheel notch. Runtime
/// tuning deferred (host is screen-recording); centralized here for one-line edits.
const WHEEL_STEP_LINE_PX: i32 = 120;
const WHEEL_STEP_PAGE_PX: i32 = 600;
const SCROLL_PRE_FOCUS_SETTLE: std::time::Duration = std::time::Duration::from_millis(30);
const SCROLL_KEY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

fn keyboard_fallback_action() -> cua_driver_core::background_input::BackgroundAction {
    super::window_keyboard_action(cua_driver_core::background_input::BackgroundAction::GenericKey)
}

/// Run `work` while keeping `scope` and `lease` alive, dropping `scope`
/// (which restores the previous key window) before `lease` (which releases the
/// per-PID mutation mutex) on both normal return and unwind.
fn run_under_key_scope_and_lease<S, L, T>(scope: S, lease: L, work: impl FnOnce() -> T) -> T {
    let _lease = lease;
    let _scope = scope;
    work()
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

/// Resolved pixel-wheel target in screen space, plus optional window-local
/// stamp + window id for backgrounded delivery.
struct WheelTarget {
    screen_x: f64,
    screen_y: f64,
    win_local: Option<(f64, f64)>,
    wid: Option<u32>,
    /// Element screen rect `[x, y, w, h]` for the cursor glide; `None` for
    /// pixel targets.
    rect: Option<[f64; 4]>,
}

pub struct ScrollTool {
    state: Arc<ToolState>,
}

impl ScrollTool {
    pub fn new(state: Arc<ToolState>) -> Self {
        Self { state }
    }
}

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

/// Wheel notches or keystroke repetitions accepted in one call. The input
/// schema advertises this range and both delivery paths enforce it.
const AMOUNT_MIN: u64 = 1;
const AMOUNT_MAX: u64 = 50;

/// Wheel point for an element: the center of its part inside the window, or
/// the center of the whole element when the window is unknown or they do not
/// overlap (the background guard then refuses it as outside the window).
fn element_wheel_point(rect: [f64; 4], window: Option<[f64; 4]>) -> (f64, f64) {
    let [x, y, w, h] = window
        .and_then(|window| crate::ax::reveal_scroll::intersect(rect, window))
        .unwrap_or(rect);
    (x + w / 2.0, y + h / 2.0)
}

fn clamp_amount(requested: u64) -> usize {
    requested.clamp(AMOUNT_MIN, AMOUNT_MAX) as usize
}

const ELECTRON_BACKGROUND_SCROLL_UNAVAILABLE: &str = "Background scroll is unavailable for \
     this Electron/Chromium window on macOS: it drops background wheel events and keystrokes, \
     and background scroll movement could not be established through accessibility. \
     Without fronting the window: find the item with a get_window_state query and act on it by \
     element_token, or make the window taller with set_window_frame. If the user allows the \
     window to come forward, retry with delivery_mode:\"foreground\" (same window_id, \
     element_token or x,y); the driver briefly fronts it, scrolls, and restores the prior \
     frontmost app.";

const ELECTRON_BACKGROUND_SCROLL_SUGGESTION: &str = "Act on the item by element_token (find it \
     with a get_window_state query) instead of scrolling, or retry with \
     delivery_mode:\"foreground\" only if the user allows the window to come forward.";

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "scroll".into(),
        description: "Scroll the target pid.\n\
            - Targeted wheel: pass `element_token` (preferred) or window-local `x, y`. Sends a real wheel event at that point, so it scrolls whatever is under it. The only way to scroll nested `overflow:auto` regions in web views.\n\
            - Keystroke: no target, just pid + direction. PageDown/PageUp (by='page') or arrows (by='line') on the focused scroller.\n\
            \n\
            Electron/Chromium windows drop background wheel events: there a background scroll reveals the content just past the edge of the scroll container under the target through accessibility (about `amount` notches); `delivery_mode:\"foreground\"` is the fallback.\n\
            `amount` is wheel notches (targeted) or key repetitions (keystroke).".into(),
        input_schema: serde_json::json!({
            "type": "object",
            // `pid` conditionally required (validated in code), not pinned in the
            // schema — keeps the contract consistent across platforms.
            "required": ["direction"],
            "properties": {
                "session": cua_driver_core::tool_schema::session_schema(),
                "pid": { "type": "integer", "description": "Target process ID. Required unless scope is \"desktop\" or element_token is supplied." },
                "direction": {
                    "type": "string",
                    "enum": ["up", "down", "left", "right"],
                    "description": "Scroll direction."
                },
                "by": {
                    "type": "string",
                    "enum": ["line", "page"],
                    "description": "Scroll granularity. Default: line."
                },
                "amount": {
                    "type": "integer",
                    "minimum": AMOUNT_MIN,
                    "maximum": AMOUNT_MAX,
                    "description": "Wheel notches or key repetitions, clamped to the maximum. Default 3."
                },
                "window_id": { "type": "integer", "description": "Window ID. Required with x/y; optional with element_token." },
                "element_token": cua_driver_core::tool_schema::element_token_schema(),
                "x": { "type": "number", "description": "Window-local screenshot X (get_window_state PNG). With y, wheel-scrolls at that point; needs window_id." },
                "y": { "type": "number", "description": "Window-local screenshot Y." },
                "scope": { "type": "string", "enum": ["window", "desktop"], "default": "window", "description": "\"desktop\" with x,y and no pid/window_id uses get_desktop_state coordinates; it always uses the real pointer, so it refuses an explicit delivery_mode \"background\" (omit delivery_mode or pass \"foreground\")." },
                "delivery_mode": cua_driver_core::tool_schema::delivery_mode_schema_with("Default \"background\": no fronting or focus steal. \"foreground\": briefly front the window, act, restore the prior app; last resort when background did not land.")
            },
            "additionalProperties": false
        }),
        read_only: false,
        destructive: false,
        idempotent: false,
        open_world: true,
    })
}

/// Resolve a desktop-scope `scroll` point into logical screen points.
///
/// Refuses with `screenshot_context_missing` when no `get_desktop_state`
/// capture is recorded for the calling session (unless bypassed by a non-null
/// `capture_id` or trusted in-process native pixels) so callers cannot
/// silently calibrate against uncapped physical pixels and then jump to the
/// downsized `get_desktop_state` image space after their first capture.
fn resolve_desktop_scroll_point(
    args: &Value,
    x: f64,
    y: f64,
    scale_factor: impl FnOnce() -> f64,
) -> Result<(f64, f64), ToolResult> {
    cua_driver_core::desktop_capture_scale::require_desktop_state("scroll", args)?;
    Ok(super::desktop_screenshot_point_for_scale(
        x,
        y,
        scale_factor(),
    ))
}

#[async_trait]
impl Tool for ScrollTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        if args.opt_str("scope").as_deref() == Some("desktop")
            && args.get("pid").is_none()
            && args.get("window_id").is_none()
        {
            let input = match parse_typed_projection::<ScrollInput>("scroll", &args) {
                Ok(input) => input,
                Err(result) => return result,
            };
            let (x, y) = (input.x, input.y);
            let direction = input.direction.as_str();
            let by = input.by.unwrap_or(ScrollBy::Line).as_str();
            let amount = clamp_amount(input.amount.unwrap_or(3));
            let step = if input.by == Some(ScrollBy::Page) {
                WHEEL_STEP_PAGE_PX
            } else {
                WHEEL_STEP_LINE_PX
            };
            let (delta_y, delta_x) = match input.direction {
                ScrollDirection::Down => (-step, 0),
                ScrollDirection::Up => (step, 0),
                ScrollDirection::Right => (0, -step),
                ScrollDirection::Left => (0, step),
            };
            let (x, y) = match resolve_desktop_scroll_point(&args, x, y, || {
                super::get_screen_size::main_screen_size().map_or(1.0, |(_, _, s)| s)
            }) {
                Ok(point) => point,
                Err(refusal) => return refusal,
            };
            if let Some(refusal) =
                super::desktop_pointer_guard::check("scroll", &args, vec![(x, y)]).await
            {
                return refusal;
            }
            let prompt = cua_driver_core::security_prompt::PromptInput::from_args(&args);
            let result = spawn_blocking(move || {
                crate::input::mouse::scroll_wheel_desktop(prompt, x, y, delta_y, delta_x, amount)
            })
            .await;
            return match result {
                Ok(Ok(())) => ToolResult::text(format!(
                    "Scrolled desktop {direction} by {by} × {amount} at ({x:.1}, {y:.1})."
                ))
                .with_structured(serde_json::json!({
                    "scope": "desktop",
                    "path": "hid",
                    "effect": "unverifiable"
                })),
                Ok(Err(error)) => {
                    crate::security_prompt::tool_result(&error).unwrap_or_else(|| {
                        ToolResult::error(format!("desktop scroll failed: {error}"))
                    })
                }
                Err(error) => ToolResult::error(format!("desktop scroll task failed: {error}")),
            };
        }
        let pid = match super::target_pid(&self.state, &args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        // delivery_mode: foreground briefly fronts the window before the
        // pixel-wheel dispatch (the explicit last resort for surfaces that drop
        // background CGEvents). Only the pixel-wheel path honors it; the
        // keystroke path is background-by-design and untouched.
        let delivery_mode = super::DeliveryMode::parse(args.opt_str("delivery_mode").as_deref());
        // Chrome-family browsers (Chrome, Brave, Edge, Vivaldi, Opera): see
        // `use_ax_scroll` below, once the window is known.
        let chromium_browser = !delivery_mode.is_foreground()
            && super::type_text::is_chromium_identity(
                &crate::apps::bundle_id_for_pid(pid).unwrap_or_default(),
            );
        let direction = match args.require_str("direction") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let by = args.str_or("by", "line");
        let amount = clamp_amount(args.u64_or("amount", 3));
        let window_id_arg = args.opt_u64("window_id");
        let resolved = match self.state.snapshots.resolve(pid, &args) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let (_, window_id, pre_focus_guard) = resolved.into_parts(window_id_arg);
        let window_id = match super::native_window_id(window_id) {
            Ok(window_id) => window_id,
            Err(error) => return error,
        };
        // Chromium renderers drop background wheel events and keystrokes; a
        // background scroll there goes through accessibility instead (below).
        // Electron apps always took that route. A Chrome-family browser takes it
        // unless the target window is the frontmost window: elsewhere the wheel
        // is dropped and used to report "Sent" while the page never moved, but
        // in front the wheel still works and also reaches content the
        // accessibility route cannot reveal (canvas and virtualized pages).
        let use_ax_scroll = !delivery_mode.is_foreground()
            && (crate::browser::ElectronJs::is_electron(pid)
                || (chromium_browser && !wheel_reaches_window(pid, window_id)));
        let pre_focus_ptr: Option<usize> = pre_focus_guard.as_ref().map(|g| g.as_ptr());

        let mut _mutation_lease: Option<super::BackgroundMutationLease> = None;

        // AppKit exposes vertical scroll-bar buttons beneath the text area's
        // AXScrollArea parent. Pressing those controls is a true
        // background-safe scroll: no activation, z-order change, or cursor move.
        if matches!(direction.as_str(), "up" | "down") {
            if let (Some(element_guard), Some(wid)) = (pre_focus_guard.clone(), window_id) {
                if !delivery_mode.is_foreground() {
                    if let Some(lease) = _mutation_lease.as_ref() {
                        if let Err(refusal_result) = lease
                            .gate_again(
                                wid,
                                pre_focus_ptr,
                                cua_driver_core::background_input::BackgroundAction::AxSemantic,
                            )
                            .await
                        {
                            return refusal_result;
                        }
                    } else {
                        match super::gate_background_window_action(
                            pid,
                            wid,
                            pre_focus_ptr,
                            cua_driver_core::background_input::BackgroundAction::AxSemantic,
                        )
                        .await
                        {
                            Ok(lease) => _mutation_lease = Some(lease),
                            Err(refusal_result) => return refusal_result,
                        }
                    }
                }
                let direction_for_ax = direction.clone();
                let by_for_ax = by.clone();
                let foreground = delivery_mode.is_foreground();
                let ax_result = spawn_blocking(move || -> anyhow::Result<(bool, bool)> {
                    if foreground {
                        let mut delivered = false;
                        let fronted = crate::input::skylight::with_foreground_assist(
                            pid as libc::pid_t,
                            wid,
                            || {
                                delivered = unsafe {
                                    scroll_native_text_area(
                                        element_guard.as_ptr() as AXUIElementRef,
                                        &direction_for_ax,
                                        &by_for_ax,
                                        amount,
                                    )
                                };
                                std::thread::sleep(std::time::Duration::from_millis(100));
                                Ok(())
                            },
                        )?;
                        Ok((delivered, fronted))
                    } else {
                        Ok((
                            unsafe {
                                scroll_native_text_area(
                                    element_guard.as_ptr() as AXUIElementRef,
                                    &direction_for_ax,
                                    &by_for_ax,
                                    amount,
                                )
                            },
                            false,
                        ))
                    }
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

        // ── Targeted wheel path ─────────────────────────────────────────────
        // A target — element (preferred) OR window-local x,y — routes the scroll
        // through a synthesized mouse-wheel event at that screen point, so the
        // renderer's hit-test delivers it to whatever element is under the
        // cursor. This is the ONLY way to scroll a nested overflow:auto region
        // that never takes keyboard focus (the keystroke path below no-ops on
        // it). No user-facing flag: presence of a target IS the switch.
        let x_arg = args
            .opt_f64("x")
            .or_else(|| args.opt_i64("x").map(|v| v as f64));
        let y_arg = args
            .opt_f64("y")
            .or_else(|| args.opt_i64("y").map(|v| v as f64));

        // Per-notch step + direction→delta mapping (sign convention lives
        // here; the mouse primitive stays sign-agnostic). macOS: +y reveals
        // content ABOVE, -y reveals BELOW; +x reveals LEFT, -x reveals RIGHT.
        let step = if by == "page" {
            WHEEL_STEP_PAGE_PX
        } else {
            WHEEL_STEP_LINE_PX
        };
        let (delta_y, delta_x): (i32, i32) = match direction.as_str() {
            "down" => (-step, 0),
            "up" => (step, 0),
            "right" => (0, -step),
            "left" => (0, step),
            _ => (-step, 0),
        };

        // Resolve a screen-space wheel target, if a target was supplied.
        let wheel_target: Option<WheelTarget> = if let Some(element_ptr) = pre_focus_ptr {
            // Revealing an element is itself an AX mutation. Prove that the
            // cached element still belongs to the exact requested window before
            // AXScrollToVisible for every direction, then keep the lease for the
            // stricter pointer revalidation below.
            let semantic_gate = if !delivery_mode.is_foreground() {
                if let Some(wid) = window_id {
                    if let Some(lease) = _mutation_lease.as_ref() {
                        lease
                            .gate_again(
                                wid,
                                Some(element_ptr),
                                cua_driver_core::background_input::BackgroundAction::AxSemantic,
                            )
                            .await
                    } else {
                        match super::gate_background_window_action(
                            pid,
                            wid,
                            Some(element_ptr),
                            cua_driver_core::background_input::BackgroundAction::AxSemantic,
                        )
                        .await
                        {
                            Ok(lease) => {
                                _mutation_lease = Some(lease);
                                Ok(())
                            }
                            Err(refusal) => Err(refusal),
                        }
                    }
                } else {
                    Ok(())
                }
            } else {
                Ok(())
            };
            // Element path: wheel at the center of the element's part inside the
            // window. Both AX coordinates and window bounds are logical top-left
            // points, so no Retina scaling is needed here.
            let wid = window_id;
            let target_guard = pre_focus_guard.clone();
            let target_task = spawn_blocking(move || {
                let _target_guard = target_guard;
                // Web content can be present in AX while its frame is below
                // the outer page viewport. Ask the accessibility hierarchy to
                // reveal the target before taking the screen-space center;
                // otherwise the wheel is posted outside the rendered window
                // and nested overflow regions never receive it.
                semantic_gate?;
                unsafe {
                    crate::ax::bindings::perform_action(
                        element_ptr as AXUIElementRef,
                        "AXScrollToVisible",
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(40));
                let rect = unsafe {
                    crate::ax::bindings::element_screen_rect(element_ptr as AXUIElementRef)
                };
                let bounds = wid.and_then(crate::windows::window_bounds_by_id);
                let window = bounds.as_ref().map(|b| [b.x, b.y, b.width, b.height]);
                Ok(rect.map(|rect| {
                    let (cx, cy) = element_wheel_point(rect, window);
                    let win_local = bounds.as_ref().map(|b| (cx - b.x, cy - b.y));
                    WheelTarget {
                        screen_x: cx,
                        screen_y: cy,
                        win_local,
                        wid,
                        rect: Some(rect),
                    }
                }))
            });
            match target_task.await {
                Ok(Ok(target)) => target,
                Ok(Err(refusal)) => return refusal,
                Err(_) => None,
            }
        } else if let (Some(mut cx), Some(mut cy)) = (x_arg, y_arg) {
            // Targeted x,y are window-local screenshot pixels and REQUIRE a
            // window_id to anchor the window→screen conversion (schema contract).
            // Without one, refuse rather than scrolling at screen-absolute coords.
            if window_id.is_none() {
                return ToolResult::error(
                    "window_id is required when scrolling by window-local x,y pixels.".to_string(),
                );
            }
            // Pixel path: x,y are window-local screenshot pixels. Mirror the
            // click pixel path — undo any session downscale, then translate
            // through the shared window frame (which refuses a window with no
            // live frame rather than scrolling at screen-absolute coords).
            let ratio = match super::screenshot_scale(&self.state, &args, pid, window_id) {
                Ok(ratio) => ratio,
                Err(refusal) => return refusal,
            };
            cx *= ratio;
            cy *= ratio;
            let Some(wid) = window_id else {
                // Unreachable: the None case refused above. Kept explicit so a
                // future edit cannot reintroduce the screen-absolute fallback.
                return ToolResult::error(
                    "window_id is required when scrolling by window-local x,y pixels.".to_string(),
                );
            };
            match super::px_frame::resolve_or_refuse(wid).await {
                Ok(frame) => {
                    let (sx, sy, lx, ly) = frame.to_screen(cx, cy);
                    Some(WheelTarget {
                        screen_x: sx,
                        screen_y: sy,
                        win_local: Some((lx, ly)),
                        wid: Some(wid),
                        rect: None,
                    })
                }
                Err(refusal) => return refusal,
            }
        } else {
            None
        };

        if use_ax_scroll && wheel_target.is_none() {
            // A named element that cannot be placed on screen must not fall back
            // to the window's center: that can scroll a different pane.
            if pre_focus_ptr.is_some() {
                return ToolResult::error(
                    "scroll: the element has no on-screen frame to scroll at; read the window \
                     again with get_window_state and retry with a current element_token or x,y"
                        .to_string(),
                );
            }
            return background_reveal_scroll(
                pid,
                window_id,
                None,
                &direction,
                (step.unsigned_abs() as usize * amount) as f64,
                pre_focus_ptr,
                &mut _mutation_lease,
            )
            .await;
        }

        if let Some(target) = wheel_target {
            if !delivery_mode.is_foreground() {
                if let Some(wid) = target.wid {
                    if let (Some((lx, ly)), Some(bounds)) =
                        (target.win_local, crate::windows::window_bounds_by_id(wid))
                    {
                        if lx < 0.0 || ly < 0.0 || lx > bounds.width || ly > bounds.height {
                            return ToolResult::error(format!(
                                "scroll: window-local point ({lx:.1}, {ly:.1}) pt lies outside \
                                 window {wid}'s {:.0}×{:.0} pt frame; background delivery \
                                 refused",
                                bounds.width, bounds.height
                            ));
                        }
                    }
                    if !use_ax_scroll {
                        let action =
                            cua_driver_core::background_input::BackgroundAction::WindowPointer;
                        // The semantic reveal gate does not authorize pointer
                        // delivery. Revalidate the stricter route immediately
                        // before proceeding to wheel dispatch.
                        if let Some(lease) = _mutation_lease.as_ref() {
                            if let Err(refusal_result) =
                                lease.gate_again(wid, pre_focus_ptr, action).await
                            {
                                return refusal_result;
                            }
                        } else {
                            match super::gate_background_window_action(
                                pid,
                                wid,
                                pre_focus_ptr,
                                action,
                            )
                            .await
                            {
                                Ok(lease) => _mutation_lease = Some(lease),
                                Err(refusal_result) => return refusal_result,
                            }
                        }
                    }
                }
            }
            let cursor_key = super::cursor_tools::resolve_cursor_key(&args);
            // Pin + glide the agent-cursor overlay to the target for visibility
            // (overlay only — does NOT move the hardware cursor). Mirrors click.
            if let Some(wid) = target.wid {
                crate::cursor::overlay::send_command(
                    cursor_key.clone(),
                    cursor_overlay::OverlayCommand::PinAbove(wid as u64),
                );
            }
            crate::cursor::overlay::animate_cursor_to_target(
                cursor_key.clone(),
                target.screen_x,
                target.screen_y,
                target.rect,
            );
            self.state.cursor_registry.update_position(
                &cursor_key,
                target.screen_x,
                target.screen_y,
            );

            // The cursor glide takes time; if the owner moved the browser out of
            // the front meanwhile, the wheel would now be dropped.
            if use_ax_scroll || (chromium_browser && !wheel_reaches_window(pid, target.wid)) {
                return background_reveal_scroll(
                    pid,
                    window_id,
                    Some((target.screen_x, target.screen_y)),
                    &direction,
                    (step.unsigned_abs() as usize * amount) as f64,
                    pre_focus_ptr,
                    &mut _mutation_lease,
                )
                .await;
            }

            let prior_front = apps::frontmost_pid();
            let snapshot = WindowChangeDetector::snapshot(prior_front);

            let WheelTarget {
                screen_x,
                screen_y,
                win_local,
                wid,
                ..
            } = target;
            let amount_ticks = amount;
            let fg = delivery_mode.is_foreground() && wid.is_some();
            let result = focus_guard::with_focus_suppressed(
                Some(pid),
                prior_front,
                "scroll.CGScrollWheel",
                || async move {
                    spawn_blocking(move || -> anyhow::Result<()> {
                        let do_it = move || -> anyhow::Result<()> {
                            crate::input::mouse::scroll_wheel_at_xy(
                                pid,
                                screen_x,
                                screen_y,
                                win_local,
                                wid,
                                delta_y,
                                delta_x,
                                amount_ticks,
                            )
                        };
                        // Foreground rung: brief front → wheel → restore prior frontmost.
                        match (fg, wid) {
                            (true, Some(w)) => {
                                crate::input::skylight::with_foreground_assist(
                                    pid as libc::pid_t,
                                    w,
                                    do_it,
                                )?;
                                Ok(())
                            }
                            _ => do_it(),
                        }
                    })
                    .await
                },
            )
            .await;

            let changes = snapshot.detect_async().await;
            let mode_label = if fg {
                " (delivery_mode:foreground)"
            } else {
                ""
            };
            return match result {
                Ok(Ok(())) => changes.result(format!("✅ Sent {direction} scroll by {by} × {amount} via pixel wheel at \
                     ({screen_x:.0}, {screen_y:.0}){mode_label} (background CGEvent; not \
                     driver-verified — confirm via screenshot)."), serde_json::json!({
                    "path": if fg { "cgevent_fg" } else { "cgevent" }, "verified": false, "effect": "unverifiable"
                })),
                Ok(Err(e)) => ToolResult::error(format!("Wheel scroll failed: {e}")),
                Err(e)     => ToolResult::error(format!("Task error: {e}")),
            };
        }

        let key = match (by.as_str(), direction.as_str()) {
            ("page", "down") | (_, "down") if by == "page" => "pagedown",
            ("page", "up") | (_, "up") if by == "page" => "pageup",
            ("line", "down") | (_, "down") => "down",
            ("line", "up") | (_, "up") => "up",
            (_, "left") => "left",
            (_, "right") => "right",
            _ => "down",
        };
        let key = key.to_owned();

        if !delivery_mode.is_foreground() {
            if let Some(wid) = window_id {
                if let Some(lease) = _mutation_lease.as_ref() {
                    if let Err(refusal_result) = lease
                        .gate_again(wid, pre_focus_ptr, keyboard_fallback_action())
                        .await
                    {
                        return refusal_result;
                    }
                } else {
                    match super::gate_background_window_action(
                        pid,
                        wid,
                        pre_focus_ptr,
                        keyboard_fallback_action(),
                    )
                    .await
                    {
                        Ok(lease) => _mutation_lease = Some(lease),
                        Err(refusal_result) => return refusal_result,
                    }
                }
            }
        }

        // The lease wait above takes time; a browser the owner moved out of the
        // front meanwhile would drop these keystrokes. Without a point, the
        // accessibility route scrolls at the window's center, so a call that
        // named an element is refused instead (it may sit in another pane).
        let scroll_distance = (step.unsigned_abs() as usize * amount) as f64;
        if chromium_browser && !wheel_reaches_window(pid, window_id) {
            return fallback_chromium_left_front(
                pid,
                window_id,
                &direction,
                scroll_distance,
                pre_focus_ptr,
                &mut _mutation_lease,
            )
            .await;
        }

        // Match press_key's exact-window transport before any focus write or
        // key post. If the addressed window cannot be made key, refuse.
        let fg = delivery_mode.is_foreground();
        let key_scope = match super::acquire_key_scope(pid, window_id, fg).await {
            Ok(scope) => scope,
            Err(refusal) => return refusal,
        };

        // Priming key-window records pauses to let the app settle; if a
        // Chrome-family window left the front meanwhile, restore the key scope
        // off the runtime and take the same accessibility fallback.
        if chromium_browser
            && key_scope
                .as_ref()
                .is_some_and(|scope| scope.posted_records())
            && !wheel_reaches_window(pid, window_id)
        {
            let _ = spawn_blocking(move || drop(key_scope)).await;
            return fallback_chromium_left_front(
                pid,
                window_id,
                &direction,
                scroll_distance,
                pre_focus_ptr,
                &mut _mutation_lease,
            )
            .await;
        }

        // ── Focus-suppression wrap (Swift WindowChangeDetector + FocusGuard) ──
        // Scroll keystrokes (PageDown / arrow) into search-box autocomplete
        // can spawn floating helper windows; rare but real. Wrap for parity
        // with the other action tools.
        //
        // The AX focus_element() pre-write also runs inside the closure so
        // any reflex activations it triggers are caught by both the wildcard
        // snapshot suppressor and the targeted FocusGuard lease.
        let prior_front = apps::frontmost_pid();
        let snapshot = WindowChangeDetector::snapshot(prior_front);
        // Share the mutation lease with the blocking worker so cancelling the
        // tool call cannot release the per-PID lock before the worker finishes
        // posting keys and drops `key_scope` (matching `set_value`), while a
        // finished call still holds the lease through observation below.
        let _mutation_lease = _mutation_lease.map(Arc::new);
        let worker_lease = _mutation_lease.clone();

        let result = focus_guard::with_focus_suppressed(
            Some(pid),
            prior_front,
            "scroll.CGEvent",
            || async move {
                spawn_blocking(move || {
                    let restore_key = key_scope
                        .as_ref()
                        .is_some_and(|scope| scope.posted_records());
                    run_under_key_scope_and_lease(
                        key_scope,
                        worker_lease,
                        || -> anyhow::Result<()> {
                            // Pre-focus the element under suppression so its
                            // side-effects are captured by the snapshot + lease.
                            if let Some(guard) = pre_focus_guard {
                                if !crate::input::ax_actions::is_element_focused(
                                    pid,
                                    guard.as_ptr(),
                                ) {
                                    let _ = crate::input::ax_actions::focus_element(guard.as_ptr());
                                    std::thread::sleep(SCROLL_PRE_FOCUS_SETTLE);
                                }
                                Dispatch::current().admit()?;
                            }
                            if let Some(wid) = window_id.filter(|_| !fg) {
                                send_background_scroll_keystrokes(pid, wid, &key, amount)?;
                            } else {
                                for sent in 0..amount {
                                    if sent != 0 {
                                        std::thread::sleep(SCROLL_KEY_INTERVAL);
                                    }
                                    crate::input::keyboard::press_key(pid, &key, &[])?;
                                }
                            }
                            // A borrowed key window must consume the last key
                            // before Drop hands the keyboard back to its sibling.
                            if restore_key && amount != 0 {
                                std::thread::sleep(SCROLL_KEY_INTERVAL);
                            }
                            Ok(())
                        },
                    )
                })
                .await
            },
        )
        .await;

        let changes = snapshot.detect_async().await;

        match result {
            Ok(Ok(())) => changes.result(
                format!(
                    "✅ Sent {direction} scroll by {by} × {amount} via keystroke \
                 (background; not driver-verified — confirm via screenshot)."
                ),
                serde_json::json!({ "path": "key_events", "verified": false }),
            ),
            Ok(Err(e)) => ToolResult::error(format!("Scroll failed: {e}")),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
    }
}

/// Whether a wheel event posted to `pid` reaches window `window_id`: the app
/// is frontmost and the window is its frontmost visible window (Chromium drops
/// wheel events for every other window). Without a window, the app's front.
fn wheel_reaches_window(pid: i32, window_id: Option<u32>) -> bool {
    let frontmost = crate::apps::frontmost_pid();
    let Some(window_id) = window_id else {
        return frontmost == Some(pid);
    };
    let mut windows = crate::windows::visible_windows_without_spaces();
    windows.retain(|window| !crate::cursor::overlay::is_overlay_window(window.window_id));
    crate::cursor::overlay::target_is_frontmost_visible_window(
        u64::from(window_id),
        frontmost,
        &windows,
    )
}

async fn fallback_chromium_left_front(
    pid: i32,
    window_id: Option<u32>,
    direction: &str,
    distance: f64,
    pre_focus_ptr: Option<usize>,
    lease: &mut Option<super::BackgroundMutationLease>,
) -> ToolResult {
    if pre_focus_ptr.is_some() {
        return ToolResult::error(
            "scroll: the browser window left the front during the call; retry the scroll"
                .to_string(),
        );
    }
    background_reveal_scroll(
        pid,
        window_id,
        None,
        direction,
        distance,
        pre_focus_ptr,
        lease,
    )
    .await
}

/// Background scroll for Electron/Chromium windows, which drop background
/// wheel events: reveal the content just past the edge of the scroll
/// container under `point` (the window's center when there is no target)
/// through accessibility. Refuses as before when no container moves.
async fn background_reveal_scroll(
    pid: i32,
    window_id: Option<u32>,
    point: Option<(f64, f64)>,
    direction: &str,
    distance: f64,
    pre_focus_ptr: Option<usize>,
    lease: &mut Option<super::BackgroundMutationLease>,
) -> ToolResult {
    let unavailable = || {
        cua_driver_core::delivery::background_unavailable_result_with_suggestion(
            ELECTRON_BACKGROUND_SCROLL_UNAVAILABLE,
            "background_unavailable",
            "Electron/Chromium windows drop background wheel events and keystrokes on macOS",
            serde_json::json!({ "effect": "refused" }),
            ELECTRON_BACKGROUND_SCROLL_SUGGESTION,
        )
    };
    let window = window_id.and_then(crate::windows::window_bounds_by_id);
    let Some(point) = point.or_else(|| {
        window
            .as_ref()
            .map(|b| (b.x + b.width / 2.0, b.y + b.height / 2.0))
    }) else {
        return unavailable();
    };
    if let Some(wid) = window_id {
        let gate = match lease.as_ref() {
            Some(lease) => {
                lease
                    .gate_again(
                        wid,
                        pre_focus_ptr,
                        cua_driver_core::background_input::BackgroundAction::AxSemantic,
                    )
                    .await
            }
            None => super::gate_background_window_action(
                pid,
                wid,
                pre_focus_ptr,
                cua_driver_core::background_input::BackgroundAction::AxSemantic,
            )
            .await
            .map(|granted| *lease = Some(granted)),
        };
        if let Err(refusal) = gate {
            return refusal;
        }
    }
    let window_rect = window.map(|b| [b.x, b.y, b.width, b.height]);
    let direction_owned = direction.to_owned();
    let outcome = spawn_blocking(move || unsafe {
        crate::ax::reveal_scroll::reveal_scroll(
            pid,
            window_id,
            point,
            window_rect,
            &direction_owned,
            distance,
        )
    })
    .await;
    match outcome {
        Ok(Some(outcome)) if !outcome.confirmed => ToolResult::text(format!(
            "Sent a {direction} scroll in the background through accessibility (the {}'s content \
             changed), but could not confirm movement in that direction; read the window again.",
            outcome.container_role
        ))
        .with_structured(serde_json::json!({
            "path": "ax",
            "verified": false,
            "effect": "unverifiable",
        })),
        Ok(Some(outcome)) => ToolResult::text(format!(
            "✅ Scrolled {direction}{} in the background through accessibility (revealed the \
             content just past the {}'s edge; this Electron/Chromium window drops background \
             wheel events).",
            outcome
                .moved
                .map_or(String::new(), |moved| format!(" about {moved:.0} pt")),
            outcome.container_role
        ))
        .with_structured(serde_json::json!({
            "path": "ax",
            "verified": false,
            "effect": "unverifiable",
        })),
        _ => unavailable(),
    }
}

unsafe fn scroll_native_text_area(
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
    if copy_string_attr(scroll_area, "AXRole").as_deref() != Some("AXScrollArea") {
        CFRelease(scroll_area as CFTypeRef);
        return false;
    }
    let mut buttons = Vec::new();
    collect_ax_buttons(scroll_area, 0, &mut buttons);
    CFRelease(scroll_area as CFTypeRef);
    if buttons.is_empty() {
        return false;
    }

    let reverse = direction == "up";
    let base = if by == "page" && buttons.len() >= 4 {
        2
    } else {
        0
    };
    let index = base + usize::from(reverse);
    let mut delivered = false;
    if let Some(target) = buttons.get(index).copied() {
        for sent in 0..amount.max(1) {
            if sent != 0 {
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            if perform_action(target, "AXPress") != kAXErrorSuccess {
                break;
            }
            delivered = true;
        }
    }
    for button in buttons {
        CFRelease(button as CFTypeRef);
    }
    delivered
}

unsafe fn collect_ax_buttons(
    element: AXUIElementRef,
    depth: usize,
    buttons: &mut Vec<AXUIElementRef>,
) {
    if depth >= 4 || buttons.len() >= 4 {
        return;
    }
    for child in copy_children(element) {
        if buttons.len() >= 4 {
            CFRelease(child as CFTypeRef);
        } else if copy_string_attr(child, "AXRole").as_deref() == Some("AXButton") {
            buttons.push(child);
        } else {
            collect_ax_buttons(child, depth + 1, buttons);
            CFRelease(child as CFTypeRef);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn key_scope_is_dropped_before_mutation_lease_on_return_and_unwind() {
        use std::cell::RefCell;
        use std::rc::Rc;

        struct RecordDrop(&'static str, Rc<RefCell<Vec<&'static str>>>);
        impl Drop for RecordDrop {
            fn drop(&mut self) {
                self.1.borrow_mut().push(self.0);
            }
        }

        let events = Rc::new(RefCell::new(Vec::new()));
        let value = run_under_key_scope_and_lease(
            RecordDrop("scope", Rc::clone(&events)),
            RecordDrop("lease", Rc::clone(&events)),
            || {
                events.borrow_mut().push("work");
                7
            },
        );
        assert_eq!(value, 7);
        assert_eq!(*events.borrow(), vec!["work", "scope", "lease"]);

        let events = Rc::new(RefCell::new(Vec::new()));
        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_under_key_scope_and_lease(
                RecordDrop("scope", Rc::clone(&events)),
                RecordDrop("lease", Rc::clone(&events)),
                || {
                    events.borrow_mut().push("panic");
                    panic!("boom");
                },
            )
        }));
        assert!(unwind.is_err());
        assert_eq!(*events.borrow(), vec!["panic", "scope", "lease"]);
    }

    #[test]
    fn amount_is_clamped_to_the_advertised_range() {
        let amount = &def().input_schema["properties"]["amount"];
        assert_eq!(amount["minimum"], serde_json::json!(AMOUNT_MIN));
        assert_eq!(amount["maximum"], serde_json::json!(AMOUNT_MAX));
        assert_eq!(clamp_amount(1100), AMOUNT_MAX as usize);
        assert_eq!(clamp_amount(0), AMOUNT_MIN as usize);
        assert_eq!(clamp_amount(3), 3);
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
        use cua_driver_core::session::{
            end_sessions_for_owner, forget_ended_sessions_with_prefix, SessionEndReason,
        };
        use cua_driver_core::session_authorization::{
            SessionAuthorizationRegistry, SessionModeCeiling,
        };
        use cua_driver_core::snapshot_store::NATIVE_WINDOW_PIXELS_ARG;
        use cua_driver_core::tool::{ToolRegistry, TrustedInvocationEvidence};
        use serde_json::json;
        use std::time::Duration;

        // Direct helper check without _session_id and without a recorded capture
        // must fail closed without touching the display-scale callback.
        let missing_session = resolve_desktop_scroll_point(
            &json!({"scope": "desktop", "x": 1000, "y": 800}),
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
        let tool = ScrollTool::new(state.clone());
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
        registry.register(Box::new(ScrollTool::new(state)));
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
            async fn invoke(&self, _args: Value) -> ToolResult {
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
                let point = match resolve_desktop_scroll_point(&args, x, y, || scale) {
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
                    "properties": { "session": { "type": "string" } },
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
        registry.register(Box::new(StubRead {
            def: ToolDef {
                name: "get_screen_size".into(),
                description: "stub screen".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": { "session": { "type": "string" } },
                }),
                read_only: true,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
            structured: json!({ "width": 1512, "height": 982, "scale_factor": 2.0 }),
        }));
        registry.register(Box::new(StubDesktopScroll {
            def: def().clone(),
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

        // 1. Fresh session refuses before get_desktop_state, even after
        // get_window_state, get_screen_size, and a failed get_desktop_state.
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
        let _ = call("t-a", "get_screen_size", json!({"session": "alpha"})).await;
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
        let _ = call("t-a", "get_screen_size", json!({"session": "alpha"})).await;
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
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use core_foundation::base::{CFRelease, CFTypeRef};
use cua_driver_contract::{ScrollBy, ScrollDirection, ScrollInput};
use cua_driver_core::desktop_state::{desktop, spawn_blocking, Dispatch};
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
/// How long a just-raised window may take to appear uncovered in
/// WindowServer's stacking order (matches `fast_path_guard`).
const FOREGROUND_RAISE_SETTLE: std::time::Duration = std::time::Duration::from_millis(250);
const FOREGROUND_RAISE_POLL: std::time::Duration = std::time::Duration::from_millis(15);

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
        pause();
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

/// Transport chosen for a targeted wheel scroll once the native AppKit
/// `AXTextArea` scrollbar-button shortcut has declined.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScrollWheelRoute {
    /// Background scroll on an Electron app, or on a Chrome-family browser
    /// whose target window is not frontmost: reveal content past the edge of
    /// the scroll container through accessibility (`AXScrollToVisible`).
    BackgroundAxReveal,
    /// Explicit foreground delivery with a concrete `window_id`: prove the
    /// exact window is active and focused, move the hardware pointer to the
    /// mapped screen point, and post `PIXEL`-unit wheel events through the
    /// global HID tap.
    ForegroundHid,
    /// Background (or window-less legacy) PID-routed `LINE`-unit wheel events
    /// via SkyLight + public `post_to_pid`; the hardware pointer is not moved.
    BackgroundPid,
}

/// Pure route decision for a targeted wheel scroll, matching `pixel_route` for
/// clicks: explicit foreground with an exact window always selects the guarded
/// global HID `PIXEL` path so Chromium/Electron and other surfaces that drop
/// PID-routed `LINE` wheel events receive real input; foreground without an
/// exact window cannot use the unaddressed HID tap.
fn select_scroll_wheel_route(
    foreground: bool,
    has_window: bool,
    is_electron: bool,
    is_chromium_browser: bool,
    wheel_reaches_target: bool,
) -> ScrollWheelRoute {
    if !foreground && (is_electron || (is_chromium_browser && !wheel_reaches_target)) {
        return ScrollWheelRoute::BackgroundAxReveal;
    }
    if foreground && has_window {
        ScrollWheelRoute::ForegroundHid
    } else {
        ScrollWheelRoute::BackgroundPid
    }
}

/// Whether the wheel path should arm reactive focus-steal suppression around
/// dispatch. Foreground HID delivery owns its temporary activation and
/// restoration through `with_foreground_hid_activation` (matching `click`,
/// `double_click`, and `hotkey`).
fn should_suppress_focus(route: ScrollWheelRoute) -> bool {
    route != ScrollWheelRoute::ForegroundHid
}

fn dispatch_targeted_wheel(
    route: ScrollWheelRoute,
    wid: Option<u32>,
    foreground_hid: impl FnOnce(u32) -> anyhow::Result<()>,
    background_pid: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    debug_assert_ne!(route, ScrollWheelRoute::BackgroundAxReveal);
    match (route, wid) {
        (ScrollWheelRoute::ForegroundHid, Some(window_id)) => foreground_hid(window_id),
        _ => background_pid(),
    }
}

fn scroll_wheel_path_label(route: ScrollWheelRoute) -> &'static str {
    match route {
        ScrollWheelRoute::ForegroundHid => "cgevent_fg",
        ScrollWheelRoute::BackgroundPid => "cgevent",
        ScrollWheelRoute::BackgroundAxReveal => "ax",
    }
}

fn scroll_wheel_delivery_note(route: ScrollWheelRoute) -> &'static str {
    match route {
        ScrollWheelRoute::ForegroundHid => {
            "foreground: exact window activated, hardware pointer moved to the target, \
             HID pixel wheel; not driver-verified — confirm via screenshot"
        }
        ScrollWheelRoute::BackgroundPid => {
            "background CGEvent; not driver-verified — confirm via screenshot"
        }
        ScrollWheelRoute::BackgroundAxReveal => {
            "background accessibility; not driver-verified — confirm via screenshot"
        }
    }
}

fn scroll_wheel_error_result(
    error: &anyhow::Error,
    route: ScrollWheelRoute,
    window_id: Option<u32>,
) -> ToolResult {
    if let Some(refusal) = crate::security_prompt::tool_result(error) {
        return refusal;
    }
    if let Some(refusal) = crate::fast_path_guard::occluded_result("scroll", error) {
        return refusal;
    }
    if route == ScrollWheelRoute::ForegroundHid {
        return super::pixel_route::foreground_unavailable(
            "Scroll",
            window_id.unwrap_or_default(),
            &error.to_string(),
        );
    }
    ToolResult::error(format!("Wheel scroll failed: {error}"))
}

/// Whether a window-local logical point lies inside `bounds` (inclusive of the
/// frame border, matching `move_cursor`).
fn local_point_in_bounds(local: (f64, f64), bounds: &crate::windows::WindowBounds) -> bool {
    let (lx, ly) = local;
    lx.is_finite()
        && ly.is_finite()
        && bounds.width.is_finite()
        && bounds.height.is_finite()
        && bounds.width > 0.0
        && bounds.height > 0.0
        && lx >= 0.0
        && ly >= 0.0
        && lx <= bounds.width
        && ly <= bounds.height
}

/// Whether a screen-space logical point lies inside `bounds`'s half-open
/// WindowServer frame `[x, x + width) × [y, y + height)`.
fn screen_point_in_bounds(point: (f64, f64), bounds: &crate::windows::WindowBounds) -> bool {
    let (x, y) = point;
    x.is_finite()
        && y.is_finite()
        && bounds.x.is_finite()
        && bounds.y.is_finite()
        && bounds.width.is_finite()
        && bounds.height.is_finite()
        && x >= bounds.x
        && x < bounds.x + bounds.width
        && y >= bounds.y
        && y < bounds.y + bounds.height
}

/// Reason a post-activation foreground HID scroll point cannot be delivered
/// safely without risking scrolling another window under the hardware pointer.
#[derive(Clone, Debug, Eq, PartialEq)]
enum ForegroundPointBlocked {
    MissingWindow,
    OutsideBounds,
    CoveredSamePid { window_id: u32 },
    CoveredOtherApp { window_id: u32, app_name: String },
}

impl ForegroundPointBlocked {
    fn refusal_reason(&self, target_wid: u32, screen: (f64, f64)) -> String {
        match self {
            Self::MissingWindow => {
                format!("window {target_wid} is no longer on screen; nothing was sent")
            }
            Self::OutsideBounds => format!(
                "point ({:.1}, {:.1}) pt is outside window {target_wid}'s live frame; \
                 nothing was sent",
                screen.0, screen.1
            ),
            Self::CoveredSamePid { window_id } => format!(
                "another window ({window_id}) covers ({:.1}, {:.1}) pt; nothing was sent",
                screen.0, screen.1
            ),
            Self::CoveredOtherApp {
                window_id,
                app_name,
            } if app_name.is_empty() => format!(
                "another app's window ({window_id}) covers ({:.1}, {:.1}) pt; nothing was sent",
                screen.0, screen.1
            ),
            Self::CoveredOtherApp {
                window_id,
                app_name,
            } => format!(
                "another app's window ({app_name}, window {window_id}) covers ({:.1}, {:.1}) pt; \
                 nothing was sent",
                screen.0, screen.1
            ),
        }
    }
}

/// Pure point-guard decision for a foreground HID scroll. Fails closed if the
/// target window is missing, `screen` lies outside its live half-open frame, or
/// another interactive window covers `screen`. Only probes `cover` once live
/// bounds containment passes.
fn decide_foreground_scroll_point(
    target_pid: i32,
    screen: (f64, f64),
    live_bounds: Option<&crate::windows::WindowBounds>,
    cover: impl FnOnce() -> crate::windows::WindowCover,
) -> Result<(), ForegroundPointBlocked> {
    let Some(bounds) = live_bounds else {
        return Err(ForegroundPointBlocked::MissingWindow);
    };
    if !screen_point_in_bounds(screen, bounds) {
        return Err(ForegroundPointBlocked::OutsideBounds);
    }
    match cover() {
        crate::windows::WindowCover::Uncovered => Ok(()),
        crate::windows::WindowCover::TargetMissing => Err(ForegroundPointBlocked::MissingWindow),
        crate::windows::WindowCover::PointOutsideTarget => {
            Err(ForegroundPointBlocked::OutsideBounds)
        }
        crate::windows::WindowCover::Covered(other) if other.pid == target_pid => {
            Err(ForegroundPointBlocked::CoveredSamePid {
                window_id: other.window_id,
            })
        }
        crate::windows::WindowCover::Covered(other) => {
            Err(ForegroundPointBlocked::CoveredOtherApp {
                window_id: other.window_id,
                app_name: other.app_name,
            })
        }
    }
}

fn wait_for_foreground_scroll_point_with(
    deadline: std::time::Instant,
    poll: std::time::Duration,
    mut check_cancel: impl FnMut() -> anyhow::Result<()>,
    mut probe: impl FnMut() -> Result<(), ForegroundPointBlocked>,
    mut wait_until: impl FnMut(std::time::Instant),
) -> anyhow::Result<Result<(), ForegroundPointBlocked>> {
    loop {
        check_cancel()?;
        match probe() {
            Ok(()) => return Ok(Ok(())),
            Err(blocked) => {
                check_cancel()?;
                let now = std::time::Instant::now();
                if now >= deadline {
                    return Ok(Err(blocked));
                }
                wait_until(deadline.min(now + poll));
            }
        }
    }
}

/// Confirm after `with_foreground_hid_activation` that `window_id` is on
/// screen, contains `screen`, and is uncovered there before warping or posting
/// a global HID wheel event.
///
/// Global HID `ScrollWheel` events route to whatever window sits under the
/// hardware pointer (even a background app), so this check is enforced even
/// when `fast_path` is `off` or `shadow`. When `fast_path` is enforcing, it
/// delegates to `fast_path_guard::ensure_uncovered` for parity with `click`.
fn ensure_foreground_scroll_point(
    pid: i32,
    window_id: u32,
    screen: (f64, f64),
) -> anyhow::Result<()> {
    if cua_driver_core::fast_path::mode().enforces() {
        crate::fast_path_guard::ensure_uncovered(pid, window_id, screen)?;
        return Ok(());
    }
    let dispatch = Dispatch::current();
    let deadline = dispatch.limit(std::time::Instant::now() + FOREGROUND_RAISE_SETTLE);
    match wait_for_foreground_scroll_point_with(
        deadline,
        FOREGROUND_RAISE_POLL,
        || dispatch.check(),
        || {
            let live_bounds = crate::windows::window_bounds_by_id(window_id);
            decide_foreground_scroll_point(pid, screen, live_bounds.as_ref(), || {
                crate::windows::window_covering(window_id, screen.0, screen.1)
            })
        },
        |until| {
            let epoch = desktop().snapshot().epoch;
            desktop().until(until, |s| (s.epoch != epoch).then_some(()));
        },
    )? {
        Ok(()) => Ok(()),
        Err(blocked) => anyhow::bail!("{}", blocked.refusal_reason(window_id, screen)),
    }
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
/// overlap (the window-bounds guard then refuses it as outside the window).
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
            let (x, y) = super::desktop_screenshot_point(x, y);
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
        // delivery_mode: foreground proves the exact target window is frontmost
        // and focused, moves the hardware pointer to the target, and posts
        // PIXEL-unit wheel events through the global HID tap (the explicit last
        // resort for surfaces such as Electron/Chromium that drop background
        // PID-routed CGEvents). Only the targeted wheel path honors it; the
        // keystroke path is background-by-design and untouched.
        let delivery_mode = super::DeliveryMode::parse(args.opt_str("delivery_mode").as_deref());
        let foreground = delivery_mode.is_foreground();
        // Chrome-family browsers (Chrome, Brave, Edge, Vivaldi, Opera): see
        // `select_scroll_wheel_route` below, once the window is known.
        let chromium_browser = !foreground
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
        let is_electron = !foreground && crate::browser::ElectronJs::is_electron(pid);
        let wheel_reaches =
            chromium_browser && !is_electron && wheel_reaches_window(pid, window_id);
        let use_ax_scroll = select_scroll_wheel_route(
            foreground,
            window_id.is_some(),
            is_electron,
            chromium_browser,
            wheel_reaches,
        ) == ScrollWheelRoute::BackgroundAxReveal;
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
                let ax_result = spawn_blocking(move || -> anyhow::Result<(bool, bool)> {
                    if foreground {
                        if !unsafe {
                            is_native_text_area_scroll_candidate(
                                element_guard.as_ptr() as AXUIElementRef
                            )
                        } {
                            return Ok((false, false));
                        }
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
                                if delivered {
                                    std::thread::sleep(std::time::Duration::from_millis(100));
                                }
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
            if let Some(wid) = target.wid {
                if let Some(bounds) = crate::windows::window_bounds_by_id(wid) {
                    let local = target
                        .win_local
                        .unwrap_or((target.screen_x - bounds.x, target.screen_y - bounds.y));
                    if !local_point_in_bounds(local, &bounds) {
                        return ToolResult::error(format!(
                            "scroll: window-local point ({:.1}, {:.1}) pt lies outside window \
                             {wid}'s {:.0}×{:.0} pt frame. Re-read coordinates from a fresh \
                             get_window_state screenshot.",
                            local.0, local.1, bounds.width, bounds.height
                        ));
                    }
                }
                if !foreground && !use_ax_scroll {
                    let action = cua_driver_core::background_input::BackgroundAction::WindowPointer;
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
                        match super::gate_background_window_action(pid, wid, pre_focus_ptr, action)
                            .await
                        {
                            Ok(lease) => _mutation_lease = Some(lease),
                            Err(refusal_result) => return refusal_result,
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
            )
            .await;
            self.state.cursor_registry.update_position(
                &cursor_key,
                target.screen_x,
                target.screen_y,
            );

            // The cursor glide takes time; if the owner moved the browser out of
            // the front meanwhile, the wheel would now be dropped.
            let wheel_reaches =
                chromium_browser && !is_electron && wheel_reaches_window(pid, target.wid);
            let route = select_scroll_wheel_route(
                foreground,
                target.wid.is_some(),
                is_electron,
                chromium_browser,
                wheel_reaches,
            );
            if route == ScrollWheelRoute::BackgroundAxReveal {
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
            let suppress_focus = should_suppress_focus(route);
            let snapshot = if suppress_focus {
                WindowChangeDetector::snapshot(prior_front)
            } else {
                WindowChangeDetector::snapshot_without_suppression(prior_front)
            };
            let prompt = cua_driver_core::security_prompt::PromptInput::from_args(&args);

            let WheelTarget {
                screen_x,
                screen_y,
                win_local,
                wid,
                ..
            } = target;
            let amount_ticks = amount;
            let result = focus_guard::with_focus_suppressed(
                suppress_focus.then_some(pid),
                prior_front,
                "scroll.CGScrollWheel",
                || async move {
                    spawn_blocking(move || -> anyhow::Result<()> {
                        // Foreground rung: prove the exact window is focused,
                        // verify the mapped point still lies inside its live
                        // uncovered frame (global HID wheel events hit whatever
                        // window is under the hardware pointer), move the
                        // hardware pointer to the target, post PIXEL-unit wheel
                        // events at the HID tap, then restore the prior
                        // frontmost app.
                        dispatch_targeted_wheel(
                            route,
                            wid,
                            |w| {
                                crate::input::skylight::with_foreground_hid_activation(
                                    pid as libc::pid_t,
                                    w,
                                    || {
                                        ensure_foreground_scroll_point(
                                            pid,
                                            w,
                                            (screen_x, screen_y),
                                        )?;
                                        crate::input::mouse::scroll_wheel_desktop(
                                            prompt,
                                            screen_x,
                                            screen_y,
                                            delta_y,
                                            delta_x,
                                            amount_ticks,
                                        )
                                    },
                                )
                            },
                            || {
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
                            },
                        )
                    })
                    .await
                },
            )
            .await;

            let changes = super::finish_window_observation(snapshot).await;
            let mode_label = if route == ScrollWheelRoute::ForegroundHid {
                " (delivery_mode:foreground)"
            } else {
                ""
            };
            return match result {
                Ok(Ok(())) => ToolResult::text(format!(
                    "✅ Sent {direction} scroll by {by} × {amount} via pixel wheel at \
                     ({screen_x:.0}, {screen_y:.0}){mode_label} ({}).{}",
                    scroll_wheel_delivery_note(route),
                    changes.result_suffix()
                ))
                .with_structured(serde_json::json!({
                    "path": scroll_wheel_path_label(route),
                    "verified": false,
                    "effect": "unverifiable"
                })),
                Ok(Err(e)) => scroll_wheel_error_result(&e, route, wid),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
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
                    run_under_key_scope_and_lease(key_scope, worker_lease, || {
                        // Pre-focus the element under suppression so its
                        // side-effects are captured by the snapshot + lease.
                        if let Some(guard) = pre_focus_guard {
                            let _ = crate::input::ax_actions::focus_element(guard.as_ptr());
                            std::thread::sleep(SCROLL_PRE_FOCUS_SETTLE);
                            Dispatch::current().admit()?;
                        }
                        if let Some(wid) = window_id.filter(|_| !fg) {
                            send_background_scroll_keystrokes(pid, wid, &key, amount)
                        } else {
                            for _ in 0..amount {
                                crate::input::keyboard::press_key(pid, &key, &[])?;
                                std::thread::sleep(SCROLL_KEY_INTERVAL);
                            }
                            Ok(())
                        }
                    })
                })
                .await
            },
        )
        .await;

        let changes = super::finish_window_observation(snapshot).await;

        match result {
            Ok(Ok(())) => ToolResult::text(format!(
                "✅ Sent {direction} scroll by {by} × {amount} via keystroke \
                 (background; not driver-verified — confirm via screenshot).{}",
                changes.result_suffix()
            ))
            .with_structured(serde_json::json!({ "path": "key_events", "verified": false })),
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

/// Pure role/parent precondition for [`scroll_native_text_area`]: AppKit's
/// scrollbar-button shortcut only applies to an `AXTextArea` whose direct
/// parent is an `AXScrollArea`.
fn should_try_native_text_area_scroll(
    element_role: Option<&str>,
    parent_role: Option<&str>,
) -> bool {
    element_role == Some("AXTextArea") && parent_role == Some("AXScrollArea")
}

/// Check the [`scroll_native_text_area`] precondition without fronting the
/// window, so foreground `element_token` scrolls on non-`AXTextArea` controls
/// (such as Electron/Chromium views) skip `with_foreground_assist` and front
/// once via `with_foreground_hid_activation`.
unsafe fn is_native_text_area_scroll_candidate(element: AXUIElementRef) -> bool {
    let element_role = copy_string_attr(element, "AXRole");
    if element_role.as_deref() != Some("AXTextArea") {
        return false;
    }
    let Some(parent) = copy_element_attr(element, "AXParent") else {
        return false;
    };
    let parent_role = copy_string_attr(parent, "AXRole");
    CFRelease(parent as CFTypeRef);
    should_try_native_text_area_scroll(element_role.as_deref(), parent_role.as_deref())
}

unsafe fn scroll_native_text_area(
    element: AXUIElementRef,
    direction: &str,
    by: &str,
    amount: usize,
) -> bool {
    let element_role = copy_string_attr(element, "AXRole");
    if element_role.as_deref() != Some("AXTextArea") {
        return false;
    }
    let Some(scroll_area) = copy_element_attr(element, "AXParent") else {
        return false;
    };
    let parent_role = copy_string_attr(scroll_area, "AXRole");
    if !should_try_native_text_area_scroll(element_role.as_deref(), parent_role.as_deref()) {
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
        for _ in 0..amount.max(1) {
            if perform_action(target, "AXPress") != kAXErrorSuccess {
                break;
            }
            delivered = true;
            std::thread::sleep(std::time::Duration::from_millis(30));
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
        assert_eq!((sent, pauses), (3, 3));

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

    #[test]
    fn scroll_wheel_route_selects_foreground_hid_for_every_window_targeted_app() {
        for is_electron in [false, true] {
            for is_chromium in [false, true] {
                for wheel_reaches in [false, true] {
                    assert_eq!(
                        select_scroll_wheel_route(
                            true,
                            true,
                            is_electron,
                            is_chromium,
                            wheel_reaches
                        ),
                        ScrollWheelRoute::ForegroundHid,
                        "foreground with exact window must use HID for electron={is_electron}, \
                         chromium={is_chromium}, wheel_reaches={wheel_reaches}"
                    );
                    assert_eq!(
                        select_scroll_wheel_route(
                            true,
                            false,
                            is_electron,
                            is_chromium,
                            wheel_reaches
                        ),
                        ScrollWheelRoute::BackgroundPid,
                        "foreground without an exact window cannot use the unaddressed HID tap"
                    );
                }
            }
        }
    }

    #[test]
    fn scroll_wheel_route_preserves_background_electron_chromium_and_native_routes() {
        // Electron in background always goes through accessibility reveal.
        for has_window in [false, true] {
            for wheel_reaches in [false, true] {
                assert_eq!(
                    select_scroll_wheel_route(false, has_window, true, false, wheel_reaches),
                    ScrollWheelRoute::BackgroundAxReveal
                );
            }
        }
        // Chrome-family browser in background uses AX reveal unless frontmost.
        assert_eq!(
            select_scroll_wheel_route(false, true, false, true, false),
            ScrollWheelRoute::BackgroundAxReveal
        );
        assert_eq!(
            select_scroll_wheel_route(false, true, false, true, true),
            ScrollWheelRoute::BackgroundPid
        );
        // Native apps in background stay on PID-routed wheel events.
        for has_window in [false, true] {
            for wheel_reaches in [false, true] {
                assert_eq!(
                    select_scroll_wheel_route(false, has_window, false, false, wheel_reaches),
                    ScrollWheelRoute::BackgroundPid
                );
            }
        }
    }

    #[test]
    fn foreground_hid_scroll_disables_reactive_focus_suppression_and_routes_dispatch() {
        assert!(!should_suppress_focus(ScrollWheelRoute::ForegroundHid));
        assert!(should_suppress_focus(ScrollWheelRoute::BackgroundPid));
        assert!(should_suppress_focus(ScrollWheelRoute::BackgroundAxReveal));

        let mut called_hid = None;
        let mut called_pid = false;
        dispatch_targeted_wheel(
            ScrollWheelRoute::ForegroundHid,
            Some(77),
            |wid| {
                called_hid = Some(wid);
                Ok(())
            },
            || {
                called_pid = true;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(called_hid, Some(77));
        assert!(!called_pid);

        for (route, wid) in [
            (ScrollWheelRoute::BackgroundPid, Some(77)),
            (ScrollWheelRoute::BackgroundPid, None),
            (ScrollWheelRoute::ForegroundHid, None),
        ] {
            let mut hid = false;
            let mut pid = false;
            dispatch_targeted_wheel(
                route,
                wid,
                |_| {
                    hid = true;
                    Ok(())
                },
                || {
                    pid = true;
                    Ok(())
                },
            )
            .unwrap();
            assert!(!hid, "{route:?} / {wid:?} must not use HID");
            assert!(pid, "{route:?} / {wid:?} must fall back to PID");
        }
    }

    #[test]
    fn scroll_wheel_route_labels_notes_and_errors_match_actual_transport() {
        assert_eq!(
            scroll_wheel_path_label(ScrollWheelRoute::ForegroundHid),
            "cgevent_fg"
        );
        assert_eq!(
            scroll_wheel_path_label(ScrollWheelRoute::BackgroundPid),
            "cgevent"
        );
        assert_eq!(
            scroll_wheel_path_label(ScrollWheelRoute::BackgroundAxReveal),
            "ax"
        );

        let fg_note = scroll_wheel_delivery_note(ScrollWheelRoute::ForegroundHid);
        assert!(fg_note.contains("hardware pointer moved"), "{fg_note}");
        assert!(fg_note.contains("HID pixel wheel"), "{fg_note}");
        assert!(!fg_note.contains("background CGEvent"), "{fg_note}");
        assert!(scroll_wheel_delivery_note(ScrollWheelRoute::BackgroundPid)
            .contains("background CGEvent"));

        let prompt_err = anyhow::Error::new(crate::security_prompt::PromptProtected {
            owner: "SecurityAgent".into(),
        });
        let prompt_res =
            scroll_wheel_error_result(&prompt_err, ScrollWheelRoute::ForegroundHid, Some(77));
        let expected_prompt = crate::security_prompt::PromptProtected {
            owner: "SecurityAgent".into(),
        }
        .result();
        assert_eq!(prompt_res.is_error, Some(true));
        assert_eq!(
            prompt_res.structured_content,
            expected_prompt.structured_content
        );

        let occluded_err = anyhow::Error::new(crate::fast_path_guard::Occluded::for_test(
            42,
            77,
            "another app's window is at the point",
            1.5,
        ));
        let occluded_res =
            scroll_wheel_error_result(&occluded_err, ScrollWheelRoute::ForegroundHid, Some(77));
        assert_eq!(occluded_res.is_error, Some(true));
        let occluded_body = occluded_res
            .structured_content
            .expect("occluded refusal carries structured payload");
        assert_eq!(occluded_body["code"], "window_changed");
        assert_eq!(occluded_body["reason"], "occluded");
        assert_eq!(occluded_body["effect"], "refused");

        let fg_err = scroll_wheel_error_result(
            &anyhow::anyhow!("exact target window did not become focused"),
            ScrollWheelRoute::ForegroundHid,
            Some(77),
        );
        assert_eq!(fg_err.is_error, Some(true));
        assert_eq!(
            fg_err.structured_content.as_ref().unwrap()["code"],
            "foreground_unavailable"
        );

        let bg_err = scroll_wheel_error_result(
            &anyhow::anyhow!("post failed"),
            ScrollWheelRoute::BackgroundPid,
            Some(77),
        );
        assert_eq!(bg_err.is_error, Some(true));
        assert!(bg_err.structured_content.is_none());
    }

    #[test]
    fn local_point_in_bounds_rejects_outside_degenerate_and_non_finite_points() {
        use crate::windows::WindowBounds;

        let bounds = WindowBounds {
            x: 100.0,
            y: 50.0,
            width: 800.0,
            height: 600.0,
        };
        for inside in [(0.0, 0.0), (400.0, 300.0), (800.0, 600.0)] {
            assert!(local_point_in_bounds(inside, &bounds), "{inside:?}");
        }
        for outside in [
            (-0.1, 300.0),
            (400.0, -0.1),
            (800.1, 300.0),
            (400.0, 600.1),
            (f64::NAN, 10.0),
            (10.0, f64::INFINITY),
            (f64::NEG_INFINITY, 10.0),
        ] {
            assert!(!local_point_in_bounds(outside, &bounds), "{outside:?}");
        }
        for degenerate in [
            WindowBounds {
                width: 0.0,
                ..bounds.clone()
            },
            WindowBounds {
                height: 0.0,
                ..bounds.clone()
            },
            WindowBounds {
                width: -10.0,
                ..bounds.clone()
            },
            WindowBounds {
                height: f64::NAN,
                ..bounds.clone()
            },
        ] {
            assert!(!local_point_in_bounds((0.0, 0.0), &degenerate));
        }

        // An element completely outside the window falls back to its own center,
        // which the shared window-bounds guard then rejects for both background
        // and foreground targeted wheel scrolls.
        let (sx, sy) = element_wheel_point(
            [100.0, 900.0, 200.0, 100.0],
            Some([bounds.x, bounds.y, bounds.width, bounds.height]),
        );
        assert!(!local_point_in_bounds(
            (sx - bounds.x, sy - bounds.y),
            &bounds
        ));
    }

    #[test]
    fn foreground_scroll_point_guard_enforces_live_bounds_and_occlusion() {
        use crate::windows::{WindowBounds, WindowCover, WindowDescription};
        use std::time::{Duration, Instant};

        let bounds = WindowBounds {
            x: 100.0,
            y: 50.0,
            width: 800.0,
            height: 600.0,
        };
        let other_app = WindowDescription {
            window_id: 9,
            pid: 99,
            app_name: "Other".into(),
            title: String::new(),
            bounds: bounds.clone(),
            layer: 8,
            is_on_screen: true,
            alpha: 1.0,
        };
        let same_pid = WindowDescription {
            pid: 42,
            ..other_app.clone()
        };
        let unnamed_other = WindowDescription {
            app_name: String::new(),
            ..other_app.clone()
        };

        // Uncovered points strictly inside the half-open live frame pass.
        for point in [(100.0, 50.0), (500.0, 350.0), (899.5, 649.5)] {
            assert_eq!(
                decide_foreground_scroll_point(42, point, Some(&bounds), || {
                    WindowCover::Uncovered
                }),
                Ok(()),
                "{point:?}"
            );
        }

        // Missing live bounds fail closed without probing occlusion.
        assert_eq!(
            decide_foreground_scroll_point(42, (500.0, 350.0), None, || {
                panic!("missing window must not probe occlusion")
            }),
            Err(ForegroundPointBlocked::MissingWindow)
        );
        assert_eq!(
            decide_foreground_scroll_point(42, (500.0, 350.0), Some(&bounds), || {
                WindowCover::TargetMissing
            }),
            Err(ForegroundPointBlocked::MissingWindow)
        );

        // Out-of-bounds points (including moved/resized frames and the excluded
        // right/bottom edges) fail closed without probing occlusion.
        for point in [
            (99.9, 50.0),
            (100.0, 49.9),
            (900.0, 350.0),
            (500.0, 650.0),
            (f64::NAN, 350.0),
        ] {
            assert_eq!(
                decide_foreground_scroll_point(42, point, Some(&bounds), || {
                    panic!("out-of-bounds point must not probe occlusion")
                }),
                Err(ForegroundPointBlocked::OutsideBounds),
                "{point:?}"
            );
        }
        assert_eq!(
            decide_foreground_scroll_point(42, (500.0, 350.0), Some(&bounds), || {
                WindowCover::PointOutsideTarget
            }),
            Err(ForegroundPointBlocked::OutsideBounds)
        );

        // Covering windows (same PID or another app) fail closed.
        assert_eq!(
            decide_foreground_scroll_point(42, (500.0, 350.0), Some(&bounds), || {
                WindowCover::Covered(same_pid.clone())
            }),
            Err(ForegroundPointBlocked::CoveredSamePid { window_id: 9 })
        );
        assert_eq!(
            decide_foreground_scroll_point(42, (500.0, 350.0), Some(&bounds), || {
                WindowCover::Covered(other_app.clone())
            }),
            Err(ForegroundPointBlocked::CoveredOtherApp {
                window_id: 9,
                app_name: "Other".into(),
            })
        );
        assert!(ForegroundPointBlocked::CoveredOtherApp {
            window_id: 9,
            app_name: unnamed_other.app_name,
        }
        .refusal_reason(77, (500.0, 350.0))
        .contains("another app's window (9)"));

        // Every blocked reason formats clearly and maps to foreground_unavailable.
        for (blocked, snippet) in [
            (ForegroundPointBlocked::MissingWindow, "no longer on screen"),
            (ForegroundPointBlocked::OutsideBounds, "outside window 77"),
            (
                ForegroundPointBlocked::CoveredSamePid { window_id: 9 },
                "another window (9)",
            ),
            (
                ForegroundPointBlocked::CoveredOtherApp {
                    window_id: 9,
                    app_name: "Other".into(),
                },
                "Other, window 9",
            ),
        ] {
            let reason = blocked.refusal_reason(77, (500.0, 350.0));
            assert!(reason.contains(snippet), "{reason}");
            assert!(reason.contains("nothing was sent"), "{reason}");
            let result = scroll_wheel_error_result(
                &anyhow::anyhow!("{reason}"),
                ScrollWheelRoute::ForegroundHid,
                Some(77),
            );
            assert_eq!(result.is_error, Some(true));
            assert_eq!(
                result.structured_content.as_ref().unwrap()["code"],
                "foreground_unavailable"
            );
        }

        // Wait loop retries until uncovered, fails closed at deadline, and stops on cancel.
        let mut states = [
            Err(ForegroundPointBlocked::CoveredSamePid { window_id: 9 }),
            Err(ForegroundPointBlocked::OutsideBounds),
            Ok(()),
        ]
        .into_iter();
        let mut waits = 0usize;
        assert_eq!(
            wait_for_foreground_scroll_point_with(
                Instant::now() + Duration::from_secs(1),
                Duration::from_millis(1),
                || Ok(()),
                || states.next().unwrap_or(Ok(())),
                |_| waits += 1,
            )
            .unwrap(),
            Ok(())
        );
        assert_eq!(waits, 2);

        assert_eq!(
            wait_for_foreground_scroll_point_with(
                Instant::now(),
                Duration::from_millis(1),
                || Ok(()),
                || Err(ForegroundPointBlocked::MissingWindow),
                |_| panic!("must not wait after deadline"),
            )
            .unwrap(),
            Err(ForegroundPointBlocked::MissingWindow)
        );

        let mut probes = 0usize;
        let cancelled = wait_for_foreground_scroll_point_with(
            Instant::now() + Duration::from_secs(1),
            Duration::from_millis(1),
            || anyhow::bail!("cancelled"),
            || {
                probes += 1;
                Err(ForegroundPointBlocked::MissingWindow)
            },
            |_| panic!("must not wait when cancelled"),
        )
        .unwrap_err();
        assert_eq!(probes, 0);
        assert!(cancelled.to_string().contains("cancelled"), "{cancelled}");
    }

    #[test]
    fn should_try_native_text_area_scroll_requires_text_area_inside_scroll_area() {
        assert!(should_try_native_text_area_scroll(
            Some("AXTextArea"),
            Some("AXScrollArea")
        ));
        for (role, parent) in [
            (Some("AXTextArea"), None),
            (Some("AXTextArea"), Some("AXGroup")),
            (Some("AXTextArea"), Some("AXWebArea")),
            (Some("AXGroup"), Some("AXScrollArea")),
            (Some("AXWebArea"), Some("AXScrollArea")),
            (Some("AXScrollArea"), Some("AXGroup")),
            (Some("AXList"), Some("AXScrollArea")),
            (None, Some("AXScrollArea")),
            (None, None),
        ] {
            assert!(
                !should_try_native_text_area_scroll(role, parent),
                "unexpectedly tried native AXTextArea scroll for role={role:?}, parent={parent:?}"
            );
        }
    }
}

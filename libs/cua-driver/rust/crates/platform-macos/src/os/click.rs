// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Click an element through accessibility ([`element`]), or a point: the
//! element there when it takes a press ([`hit_test`]), otherwise mouse events
//! routed to the process, or real ones in the foreground.

mod element;
mod hit_test;
mod link;
#[cfg(test)]
mod tests;

use super::{
    cover,
    cursor::resolve_cursor_key,
    gate::{Asked, GateTelemetry},
    guarded::{run_input, BackgroundPixelFocus, KnownTarget},
    native::{event_transport, Native},
    pixel_route::{self, PixelClickRoute},
    px_frame, screen,
};
use crate::{
    apps,
    ax::bindings::{AXUIElementRef, Ax},
    input::{
        mouse::{button_named, click_desktop, click_pid, Aim, PidClick},
        skylight::{ForegroundHold, ForegroundTarget},
    },
    key_focus_guard::{stacked, KEY_FOCUS},
    window_change_detector::WindowChangeDetector,
    windows::ActionWindowSnapshot,
};
use async_trait::async_trait;
use cua_driver_core::{
    action_record::ActionTransport,
    background_input::BackgroundAction,
    call::Call,
    desktop_state::{spawn_blocking, Dispatch},
    interactive_input::PointerButton,
    os_backend::{
        with_foreground, BadArgument, Click, DeliveryOutcome, Event, Input, NoBackground, Perform,
        Refusal,
    },
    security_prompt::PromptInput,
};
use cursor_overlay::{OverlayCommand, OVERLAY};
use element::{
    click_refusal, ensure_enabled, ensure_observed_identity, ensure_sheet_target,
    resolve_element_click_action, validate_click_action, Admitted, AdmittedClick, ElementClick,
};
use hit_test::{press_under_point, refuse_menu_at};
use link::{resolve_live_link_point, LinkPointRefusal, PixelElementOrigin};
use std::time::Instant;

/// Threshold above which `click` emits a `warn`-level timing summary.
/// Fast clicks stay at `debug` level; `ActionResult` enforces a closed output
/// schema (`additionalProperties: false`), so `timings_ms` is emitted via
/// structured tracing rather than published.
const SLOW_CLICK_LOG_MS: u64 = 1_000;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
struct ClickTimings {
    aim: u64,
    aim_px_frame: u64,
    aim_gate: u64,
    aim_gate_gathers: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    aim_gate_ax_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    aim_gate_lock_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    aim_gate_stop: Option<&'static str>,
    menu_check: u64,
    hit_test: u64,
    popup_and_route: u64,
    prefocus: u64,
    focus_enter: u64,
    deliver: u64,
    focus_restore: u64,
    watch_detect: u64,
    total: u64,
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

fn should_log_slow_click_timings(timings: &ClickTimings) -> bool {
    timings.total > SLOW_CLICK_LOG_MS
}

fn log_click_timings(
    pid: i32,
    window_id: Option<u32>,
    kind: &str,
    foreground: bool,
    ok: bool,
    timings: &ClickTimings,
) {
    if should_log_slow_click_timings(timings) {
        let timings_json = serde_json::to_string(timings).unwrap_or_default();
        tracing::warn!(
            pid,
            window_id = ?window_id,
            kind,
            foreground,
            ok,
            aim_ms = timings.aim,
            aim_px_frame_ms = timings.aim_px_frame,
            aim_gate_ms = timings.aim_gate,
            aim_gate_gathers = timings.aim_gate_gathers,
            aim_gate_ax_ms = timings.aim_gate_ax_ms,
            aim_gate_lock_ms = timings.aim_gate_lock_ms,
            aim_gate_stop = timings.aim_gate_stop,
            menu_check_ms = timings.menu_check,
            hit_test_ms = timings.hit_test,
            popup_and_route_ms = timings.popup_and_route,
            prefocus_ms = timings.prefocus,
            focus_enter_ms = timings.focus_enter,
            deliver_ms = timings.deliver,
            focus_restore_ms = timings.focus_restore,
            watch_detect_ms = timings.watch_detect,
            total_ms = timings.total,
            timings_ms = %timings_json,
            "click timing summary"
        );
    } else if tracing::enabled!(tracing::Level::DEBUG) {
        let timings_json = serde_json::to_string(timings).unwrap_or_default();
        tracing::debug!(
            pid,
            window_id = ?window_id,
            kind,
            foreground,
            ok,
            aim_ms = timings.aim,
            aim_px_frame_ms = timings.aim_px_frame,
            aim_gate_ms = timings.aim_gate,
            aim_gate_gathers = timings.aim_gate_gathers,
            aim_gate_ax_ms = timings.aim_gate_ax_ms,
            aim_gate_lock_ms = timings.aim_gate_lock_ms,
            aim_gate_stop = timings.aim_gate_stop,
            menu_check_ms = timings.menu_check,
            hit_test_ms = timings.hit_test,
            popup_and_route_ms = timings.popup_and_route,
            prefocus_ms = timings.prefocus,
            focus_enter_ms = timings.focus_enter,
            deliver_ms = timings.deliver,
            focus_restore_ms = timings.focus_restore,
            watch_detect_ms = timings.watch_detect,
            total_ms = timings.total,
            timings_ms = %timings_json,
            "click timing summary"
        );
    }
}

/// Focus posture for the raw pixel transport after AX hit-testing has failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PixelActivationPolicy {
    /// Standard background delivery: suppress activation of the target.
    SuppressTarget,
    /// Left-click with a concrete window: intentionally make the target
    /// AppKit-active without raising it, while suppressing every other app.
    AllowTargetWithoutRaise,
    /// Explicit foreground rung owns its brief activation and restoration.
    ForegroundAssist,
}

/// Whether the background pixel path may probe `AXUIElementCopyElementAtPosition`
/// and satisfy the click with `AXPress` instead of posting a routed pointer
/// event. Element-originated link clicks skip the hit-test because we already
/// addressed a link without `AXPress`, and a SwiftUI hit-test can return an
/// enclosing `AXStaticText` or pressable row container instead of the link.
fn should_run_px_hit_test(
    from_element: bool,
    button: &str,
    count: usize,
    modifiers: &[String],
) -> bool {
    !from_element && button == "left" && count == 1 && modifiers.is_empty()
}

fn pixel_activation_policy(
    button: &str,
    effective_foreground: bool,
    has_window: bool,
    route: PixelClickRoute,
) -> PixelActivationPolicy {
    if effective_foreground {
        PixelActivationPolicy::ForegroundAssist
    } else if button == "left" && has_window && route == PixelClickRoute::BackgroundPid {
        PixelActivationPolicy::AllowTargetWithoutRaise
    } else {
        PixelActivationPolicy::SuppressTarget
    }
}

/// Preserve the frontmost pid observed before a failed background PX hit-test
/// AX dispatch when the target is still frontmost on fallthrough to the raw
/// pixel path, so the pixel path restores the user's app instead of treating
/// the focus-stealing target as the prior frontmost app.
fn effective_prior_front(
    preserved_prior: Option<i32>,
    current_front: Option<i32>,
    target_pid: i32,
) -> Option<i32> {
    match preserved_prior {
        Some(prior) if prior != target_pid && current_front == Some(target_pid) => Some(prior),
        _ => current_front,
    }
}

/// Choose the `known_front` observation passed to `KeyFocus::suppressed_with_front`
/// on the raw pixel click path. After a failed AX hit-test dispatch, when
/// `restore_to` differs from `current_front`, or after `focus_without_raise`,
/// return `None` so `protect_with_front` reads the live frontmost pid instead
/// of treating a stale restore target as currently frontmost.
fn pixel_suppress_known_front(
    hit_test_attempted: bool,
    restore_to: Option<i32>,
    current_front: Option<i32>,
    known_front: Option<Option<i32>>,
    focus_without_raise: bool,
) -> Option<Option<i32>> {
    if hit_test_attempted || focus_without_raise || restore_to != current_front {
        None
    } else {
        known_front
    }
}

/// A resolved window or screen point, with everything read about its window on
/// the way: one lookup of its owner and frame serves every check.
pub(crate) struct PixelClick {
    pid: i32,
    /// Its window is the target, when the call names one.
    aim: Aim,
    action: String,
    button: String,
    count: usize,
    modifiers: Vec<String>,
    /// The link the point is the centre of.
    origin: Option<PixelElementOrigin>,
    snapshot: ActionWindowSnapshot,
    /// The element read at the point, or `None` when it must be read again.
    under_point: Option<Option<Ax>>,
}

/// What a click is aimed at.
pub(crate) struct ClickAim {
    started: Instant,
    timings: ClickTimings,
    to: ClickTarget,
}

enum ClickTarget {
    Element(Box<AdmittedClick>),
    Pixel(Box<PixelClick>),
}

#[async_trait]
impl Perform<Click> for Native {
    type Aim = ClickAim;

    async fn on_screen(&self, input: Input<Self, Click>) -> Result<DeliveryOutcome, Refusal> {
        let started = Instant::now();
        let mut timings = ClickTimings::default();
        let clicked = self.desktop_click(input, &mut timings).await;
        timings.total = elapsed_ms(started);
        log_click_timings(0, None, "desktop", true, clicked.is_ok(), &timings);
        clicked
    }

    async fn aim(&self, input: &Input<Self, Click>) -> Result<ClickAim, Refusal> {
        let started = Instant::now();
        let mut timings = ClickTimings::default();
        let aimed = self.aim_click(input, &mut timings).await;
        timings.aim = elapsed_ms(started);
        match aimed {
            Ok(to) => Ok(ClickAim {
                started,
                timings,
                to,
            }),
            Err(refusal) => {
                timings.total = timings.aim;
                let window = input.window_id.and_then(|id| u32::try_from(id).ok());
                let foreground = input.call.delivery.is_foreground();
                log_click_timings(input.pid as i32, window, "aim", foreground, false, &timings);
                Err(refusal)
            }
        }
    }

    /// The overlay goes above the target window before the cursor moves, so it
    /// is already in its place while it glides in, whichever way the click is
    /// sent afterwards.
    async fn show(&self, input: &Input<Self, Click>, aim: &ClickAim) {
        let key = resolve_cursor_key(&input.call);
        let (window, point) = match &aim.to {
            ClickTarget::Element(click) => (Some(click.window_id()), click.center()),
            ClickTarget::Pixel(click) => {
                (click.aim.window.map(|(wid, _)| wid), Some(click.aim.screen))
            }
        };
        let Some((x, y)) = point.filter(|_| Dispatch::draw_cursor() && !key.is_empty()) else {
            return;
        };
        if let Some(wid) = window {
            OVERLAY.send(&key, OverlayCommand::PinAbove(wid.into()));
        }
        self.state.cursor_registry.aim(&key, x, y);
    }

    async fn behind(
        &self,
        input: Input<Self, Click>,
        aim: ClickAim,
    ) -> Result<DeliveryOutcome, Refusal> {
        self.deliver_click(input, aim).await
    }

    /// Without a window there is nothing to bring forward, so the click goes
    /// to the process all the same.
    async fn in_front(
        &self,
        input: Input<Self, Click>,
        aim: ClickAim,
    ) -> Result<DeliveryOutcome, Refusal> {
        self.deliver_click(input, aim).await
    }
}

impl Native {
    async fn aim_click(
        &self,
        input: &Input<Self, Click>,
        timings: &mut ClickTimings,
    ) -> Result<ClickTarget, Refusal> {
        let pid = input.pid as i32;
        let (index, window_id, element) = self.target(input)?;
        let Click {
            button,
            count,
            modifiers,
            action,
            debug_image_out,
            ..
        } = &input.action;
        if element.is_none() {
            validate_click_action(action, None)
                .map_err(|error| Refusal::failed(format!("click: {error}")))?;
        }
        let mode = input.call.delivery;
        let foreground = mode.is_foreground();
        // PID-routed key transitions can look correct for one AX poll and then
        // collapse to a plain click once AppKit resolves the gesture. Refuse
        // that false-success path. The explicit foreground rung uses physical
        // HID modifier transitions under an exact-window activation guard.
        if !modifiers.is_empty() && (!foreground || window_id.is_none()) {
            let event = Event::Click;
            return Err(NoBackground::Modifiers { event }.into());
        }
        if let (Some(idx), Some(wid), Some(element)) = (index, window_id, element) {
            let click = ElementClick {
                pid,
                wid,
                idx,
                element,
                mode,
                action: resolve_element_click_action(button, action.clone()),
                button: button.clone(),
                count: *count,
                modifiers: modifiers.clone(),
                cursor_key: resolve_cursor_key(&input.call),
                prompt: input.call.prompt,
            };
            let admitted = spawn_blocking(move || click.admit())
                .await
                .map_err(Refusal::task)?;
            return Ok(match admitted? {
                Admitted::Element(click) => ClickTarget::Element(click),
                Admitted::Link(link) => {
                    let (aim, origin, snapshot) = *link;
                    ClickTarget::Pixel(Box::new(PixelClick {
                        pid,
                        aim,
                        action: "press".into(),
                        button: "left".into(),
                        count: *count,
                        modifiers: modifiers.clone(),
                        origin: Some(origin),
                        snapshot,
                        under_point: None,
                    }))
                }
            });
        }

        let point = input.point.expect("a click has an element or a point");
        let debug_image = debug_image_out.clone();
        let (aim, mut snapshot) = self
            .aim_at_pixel(&input.call, pid, window_id, point, debug_image, timings)
            .await?;
        let mut under_point = None;
        if let Some(wid) = window_id.filter(|_| !foreground) {
            let menu_started = Instant::now();
            let context = button == "right";
            let checked = refuse_menu_at(&mut snapshot, pid, wid, aim.screen, context).await;
            timings.menu_check = elapsed_ms(menu_started);
            under_point = checked?;
        }
        Ok(ClickTarget::Pixel(Box::new(PixelClick {
            pid,
            aim,
            action: action.clone(),
            button: button.clone(),
            count: *count,
            modifiers: modifiers.clone(),
            origin: None,
            snapshot,
            under_point,
        })))
    }

    async fn deliver_click(
        &self,
        input: Input<Self, Click>,
        aim: ClickAim,
    ) -> Result<DeliveryOutcome, Refusal> {
        let ClickAim {
            started,
            mut timings,
            to,
        } = aim;
        let foreground = input.call.delivery.is_foreground();
        let (kind, window, clicked) = match to {
            ClickTarget::Element(click) => {
                let window = click.window_id();
                let pulse = click.center().filter(|_| click.by_pointer());
                // The worker keeps the desktop lane and the retained element
                // through dispatch and handback, even if the async caller goes
                // away.
                let sending = Instant::now();
                let clicked = spawn_blocking(move || click.send())
                    .await
                    .unwrap_or_else(|error| Err(Refusal::task(error)));
                timings.deliver = elapsed_ms(sending);
                if let (Ok(_), Some((x, y))) = (&clicked, pulse) {
                    let key = resolve_cursor_key(&input.call);
                    self.state.cursor_registry.click(&key, x, y);
                }
                ("element", Some(window), clicked)
            }
            ClickTarget::Pixel(click) => {
                let window = click.aim.window.map(|(wid, _)| wid);
                let kind = if click.origin.is_some() {
                    "element_pixel"
                } else {
                    "pixel"
                };
                let clicked = self.click_pixel(&input.call, *click, &mut timings).await;
                (kind, window, clicked)
            }
        };
        timings.total = elapsed_ms(started);
        let pid = input.pid as i32;
        log_click_timings(pid, window, kind, foreground, clicked.is_ok(), &timings);
        clicked
    }

    /// Click a point of the desktop screenshot, whatever window is there.
    ///
    /// The pixel an agent reads off the screenshot it was handed is the pixel
    /// that gets clicked. `get_desktop_state` captures the display at native
    /// pixels and may downsize it; everything below takes logical screen points.
    async fn desktop_click(
        &self,
        input: Input<Self, Click>,
        timings: &mut ClickTimings,
    ) -> Result<DeliveryOutcome, Refusal> {
        let call = &input.call;
        let (shot_x, shot_y) = input.point.expect("desktop click requires a point");
        let Click {
            button,
            count,
            modifiers,
            ..
        } = input.action;
        let (x, y) = match call.capture_id.as_deref() {
            Some(capture_id) => {
                let bindings = &self.state.capture_bindings;
                bindings.admit_desktop_click(capture_id, call, shot_x, shot_y)?
            }
            None => screen::desktop_screenshot_point(shot_x, shot_y),
        };
        let windows = cover::check("click", call, vec![(x, y)]).await?;
        let cursors = &self.state.cursor_registry;
        let cursor_key = resolve_cursor_key(call);
        let draws = Dispatch::draw_cursor();
        if draws {
            cursors.aim(&cursor_key, x, y);
        }
        let deliver_started = Instant::now();
        let pointer = button_named(&button).unwrap_or(PointerButton::Left);
        let prompt = call.prompt;
        let clicked = run_input("desktop-scope click", move || {
            // Desktop scope is explicitly foreground and vision-driven: post
            // at the global HID tap so WindowServer delivers to the window
            // actually visible at this point. PID-posting here would silently
            // turn the foreground contract back into background delivery.
            let modifiers: Vec<&str> = modifiers.iter().map(String::as_str).collect();
            crate::input::mouse::click_desktop_with_windows(
                prompt,
                (x, y),
                pointer,
                count,
                &modifiers,
                false,
                &|| Ok(()),
                windows.as_deref(),
            )
        })
        .await;
        timings.deliver = elapsed_ms(deliver_started);
        apps::invalidate_frontmost_pid_cache();
        clicked?;
        if draws {
            cursors.click(&cursor_key, x, y);
        }
        Ok(DeliveryOutcome::untargeted(ActionTransport::MacosCgEventHid).at(x, y))
    }

    /// Turn a point of the caller's screenshot into the point to click, and
    /// admit the click. The snapshot holds what was read about the window on
    /// the way: one lookup of its owner and frame serves every check, so none
    /// can independently recapture.
    async fn aim_at_pixel(
        &self,
        call: &Call,
        pid: i32,
        window_id: Option<u32>,
        (mut x, mut y): (f64, f64),
        debug_image_out: Option<String>,
        timings: &mut ClickTimings,
    ) -> Result<(Aim, ActionWindowSnapshot), Refusal> {
        let capture_id = call.capture_id.as_deref();
        if capture_id.is_some() && debug_image_out.is_some() {
            return Err(BadArgument::CaptureWithDebugImage.into());
        }
        // Drawn before any coordinate translation, so the crosshair shows the
        // received point in the space the caller was reasoning in.
        if let Some(path) = debug_image_out {
            let wid = window_id.ok_or(BadArgument::DebugImageNeedsWindow)?;
            // The resize the calling session sees in get_window_state.
            let max_dim = self
                .state
                .session_config
                .effective_max_image_dimension(call.session(), &self.state.config.read().unwrap());
            run_input("Not dispatching click: debug_image_out", move || {
                use cua_driver_core::image_utils::{resize_png_if_needed, write_crosshair_png};
                let png = crate::capture::screenshot_window_image(wid)?.into_png()?;
                let png = resize_png_if_needed(&png, max_dim)?;
                write_crosshair_png(&png, x, y, &path)
            })
            .await?;
        }
        if capture_id.is_none() {
            let ratio = self.screenshot_scale(call, pid, window_id)?;
            x *= ratio;
            y *= ratio;
        }

        let mut snapshot = ActionWindowSnapshot::default();
        let Some(wid) = window_id else {
            if capture_id.is_some() {
                return Err(BadArgument::WindowIdRequired { tool: "click" }.into());
            }
            return Ok((Aim::desktop(x, y), snapshot));
        };
        let foreground = call.delivery.is_foreground();
        let px_started = Instant::now();
        let resolved = px_frame::resolve_or_refuse(pid, wid).await;
        timings.aim_px_frame = elapsed_ms(px_started);
        let (frame, description) = resolved?;
        snapshot.seed_window_description(description);
        if let Some(id) = capture_id {
            let bindings = &self.state.capture_bindings;
            (x, y) = bindings.admit_window_click(id, call, pid, wid, frame.native_size, (x, y))?;
        }
        let (screen, local) = frame.to_screen(x, y);
        if !foreground {
            px_frame::refuse_outside(wid, local, &frame.bounds)?;
            let gate_started = Instant::now();
            let mut telemetry = GateTelemetry::default();
            let asked = Asked::new(pid, wid, BackgroundAction::WindowPointer);
            let gate = asked.admit_from(&mut snapshot, None, &mut telemetry).await;
            timings.aim_gate = elapsed_ms(gate_started);
            timings.aim_gate_gathers = telemetry.gathers;
            timings.aim_gate_ax_ms = telemetry.ax_ms;
            timings.aim_gate_lock_ms = telemetry.lock_ms;
            timings.aim_gate_stop = telemetry.stop;
            gate?;
        }
        Ok((Aim::in_window(wid, screen, local), snapshot))
    }

    async fn click_pixel(
        &self,
        call: &Call,
        req: PixelClick,
        timings: &mut ClickTimings,
    ) -> Result<DeliveryOutcome, Refusal> {
        let cursor_key = resolve_cursor_key(call);
        let (prompt, delivery_mode) = (call.prompt, call.delivery);
        let PixelClick {
            pid,
            aim,
            action,
            button,
            count,
            modifiers,
            origin,
            mut snapshot,
            under_point,
        } = req;
        let window_id = aim.window.map(|(wid, _)| wid);
        // A requested foreground click without a window id still degrades to
        // background, matching the existing contract and result label.
        let fg = delivery_mode.is_foreground() && window_id.is_some();
        let background_wid = window_id.filter(|_| !fg);
        let (x, y) = aim.screen;
        let cursors = &self.state.cursor_registry;
        let draws = Dispatch::draw_cursor();

        // A background PX action can still use an accessibility delivery
        // backend after resolving the requested screen point. This keeps
        // targeting (PX) orthogonal to delivery (AX) and avoids making an
        // AppKit window key merely to satisfy first-mouse rules. Web
        // content takes the routed pixel path instead (see
        // `hit_test_acts_on`).
        let mut before_press = None;
        if let Some(wid) = background_wid
            .filter(|_| should_run_px_hit_test(origin.is_some(), &button, count, &modifiers))
        {
            let hit_started = Instant::now();
            let focus_only = action == "focus";
            let pressed =
                press_under_point(&mut snapshot, pid, wid, (x, y), focus_only, under_point).await;
            timings.hit_test = elapsed_ms(hit_started);
            match pressed {
                Ok(sent) => {
                    if draws {
                        cursors.click(&cursor_key, x, y);
                    }
                    return Ok(sent);
                }
                Err(failed) if focus_only => {
                    let detail = match failed {
                        Some(failed) => failed.error,
                        None => "nothing at the point takes the focus".into(),
                    };
                    return Err(NoBackground::PointFocus { detail }.into());
                }
                Err(failed) => before_press = failed.map(|failed| failed.prior_front),
            }
        }

        // The AX hit-test above presses a popup's own element when AX puts
        // it in this window (Chrome's omnibox rows). A routed event cannot.
        let popup_route_started = Instant::now();
        if let Some(wid) = background_wid {
            snapshot.invalidate_on_screen_if_epoch_changed();
            let windows = std::mem::take(snapshot.on_screen_mut());
            let checked = cover::refuse_point_under_own_popup(pid, wid, x, y, windows).await;
            match checked {
                Ok(windows) => *snapshot.on_screen_mut() = windows,
                Err(refusal) => {
                    timings.popup_and_route = elapsed_ms(popup_route_started);
                    return Err(refusal);
                }
            }
        }
        // Background delivery cannot satisfy a toolkit that reads the
        // hardware pointer; refuse before any activation or dispatch.
        let gesture = if button == "left" && modifiers.is_empty() {
            pixel_route::PointerGesture::LeftClick
        } else {
            pixel_route::PointerGesture::Other
        };
        let resolved_route = pixel_route::resolve(pid, fg, window_id, Event::Click, gesture).await;
        timings.popup_and_route = elapsed_ms(popup_route_started);
        let route = resolved_route?;
        let activation_policy = pixel_activation_policy(&button, fg, window_id.is_some(), route);

        // A pixel click can land on a "Sign In" button that opens a sheet or a
        // Safari link that activates a new tab, so it is watched as an AX press is.
        // Run `prior_front()` and `WindowChangeDetector::snapshot_*` off the
        // Tokio async worker because both can issue synchronous WindowServer IPCs.
        let prefocus_started = Instant::now();
        let undo = cua_driver_core::desktop_state::UndoWatch::arm();
        let before_press_front = before_press.flatten();
        let prefocus_result = spawn_blocking(move || {
            let current_front = snapshot.prior_front();
            let known_front = snapshot.cached_front_process_pid();
            let prior_front = effective_prior_front(before_press_front, current_front, pid);
            let on_screen = snapshot.on_screen_mut();
            let watch = match activation_policy {
                PixelActivationPolicy::SuppressTarget => {
                    WindowChangeDetector::snapshot_with_windows(prior_front, on_screen)
                }
                PixelActivationPolicy::AllowTargetWithoutRaise => {
                    WindowChangeDetector::snapshot_allowing_activation_with_windows(
                        prior_front,
                        pid,
                        on_screen,
                    )
                }
                PixelActivationPolicy::ForegroundAssist => {
                    WindowChangeDetector::snapshot_without_suppression_with_windows(
                        prior_front,
                        on_screen,
                    )
                }
            };
            (snapshot, current_front, known_front, prior_front, watch)
        })
        .await;
        timings.prefocus = elapsed_ms(prefocus_started);
        let (mut snapshot, current_front, known_front, prior_front, watch) =
            prefocus_result.map_err(Refusal::task)?;

        // A raw click can open a menu (a popup drawn without AX, a canvas
        // context menu); keep the user's key focus if it does.
        let focus_enter_started = Instant::now();
        let key_focus = if fg || current_front == Some(pid) {
            None
        } else {
            let mut on_screen = std::mem::take(snapshot.on_screen_mut());
            match spawn_blocking(move || {
                let watch = crate::key_focus_guard::protect_with_front_windows(
                    pid,
                    known_front,
                    &mut on_screen,
                );
                (watch, on_screen)
            })
            .await
            {
                Ok((watch, on_screen)) => {
                    *snapshot.on_screen_mut() = on_screen;
                    watch
                }
                Err(_) => None,
            }
        };

        let known = KnownTarget {
            front: known_front,
            owner_verified: window_id
                .and_then(|wid| snapshot.cached_window_description(wid))
                .is_some_and(|window| window.pid == pid),
            focused_window: snapshot.cached_focused_window().map(|window| window.own),
            pinned_window: window_id.filter(|_| draws),
        };
        let mut focus = None;
        if activation_policy == PixelActivationPolicy::AllowTargetWithoutRaise {
            if let Some(wid) = window_id {
                let on_screen = snapshot.on_screen().clone();
                let entered = BackgroundPixelFocus::enter(
                    undo,
                    (pid, wid),
                    prior_front,
                    known,
                    &cursor_key,
                    on_screen,
                );
                focus = match entered.await {
                    Ok(focus) => Some(focus),
                    Err(refusal) => {
                        timings.focus_enter = elapsed_ms(focus_enter_started);
                        restore_focus(None, key_focus).await;
                        return Err(refusal);
                    }
                };
            }
        }
        timings.focus_enter = elapsed_ms(focus_enter_started);
        let focus_without_raise = focus.as_ref().is_some_and(|focus| focus.without_raise);
        if focus_without_raise {
            // Focus-without-raise posted an activation record and slept to let
            // AppKit settle; drop the pre-activation snapshot. A no-op (when
            // the target window was already focused) preserves it.
            snapshot.invalidate_after_mutation();
        }

        // Pulse only after the activation settle so it visually coincides
        // with the real target click rather than the private focus prelude.
        if draws {
            cursors.click(&cursor_key, x, y);
        }

        let name = origin
            .as_ref()
            .map(|origin| (origin.role.clone(), origin.title.clone()));
        let post = PixelPost {
            pid,
            aim,
            route,
            pointer: button_named(&button).unwrap_or(PointerButton::Left),
            count,
            modifiers,
            prompt,
            owner_verified: known.owner_verified,
            origin,
        };
        let stack = snapshot.on_screen().as_deref().map(stacked);
        let suppress_known_front = pixel_suppress_known_front(
            before_press.is_some(),
            prior_front,
            current_front,
            known_front,
            focus_without_raise,
        );
        let deliver_started = Instant::now();
        let suppressed = activation_policy == PixelActivationPolicy::SuppressTarget;
        let guard = KEY_FOCUS
            .hold_with_front(
                suppressed.then_some(pid),
                prior_front,
                suppress_known_front,
                "click.pixel",
                stack,
            )
            .await;
        let result = spawn_blocking(move || post.deliver()).await;
        guard.finish_async().await;
        timings.deliver = elapsed_ms(deliver_started);

        apps::invalidate_frontmost_pid_cache();
        let restore_started = Instant::now();
        restore_focus(focus, key_focus).await;
        timings.focus_restore = elapsed_ms(restore_started);
        let watch_started = Instant::now();
        let changes = watch.detect_async().await;
        timings.watch_detect = elapsed_ms(watch_started);
        apps::invalidate_frontmost_pid_cache();

        let result = result.map_err(Refusal::task)?;
        let (x, y) = result.map_err(|error| {
            let wid = window_id.unwrap_or_default();
            pixel_click_error(pid, wid, route, &error)
        })?;
        if (x, y) != aim.screen {
            cursors.update_position(&cursor_key, x, y);
        }
        let mut sent =
            DeliveryOutcome::sent(event_transport(delivery_mode), delivery_mode).at(x, y);
        if let Some((role, title)) = name {
            sent = sent.on(role, title);
        }
        Ok(changes.after(sent))
    }
}

/// Hand the user's frontmost app, key window and key focus back after a pixel
/// click.
async fn restore_focus(
    focus: Option<BackgroundPixelFocus>,
    key_focus: Option<crate::focus::undo::OrderWatch>,
) {
    if focus.is_none() && key_focus.is_none() {
        return;
    }
    let _ = spawn_blocking(move || {
        let observed_front = focus.and_then(BackgroundPixelFocus::restore_blocking);
        if let Some(watch) = key_focus {
            watch.finish_with_observed_front(observed_front);
        }
    })
    .await;
}

fn pixel_click_error(pid: i32, wid: u32, route: PixelClickRoute, error: &anyhow::Error) -> Refusal {
    let foreground = route == PixelClickRoute::ForegroundHid;
    click_refusal(pid, wid, foreground, error).unwrap_or_else(|| {
        if foreground {
            pixel_route::foreground_unavailable("click", wid, error)
        } else {
            Refusal::failed(format!("click failed: {error}"))
        }
    })
}

/// A pixel click ready to post on the blocking pool.
struct PixelPost {
    pid: i32,
    aim: Aim,
    route: PixelClickRoute,
    pointer: PointerButton,
    count: usize,
    modifiers: Vec<String>,
    prompt: PromptInput,
    owner_verified: bool,
    origin: Option<PixelElementOrigin>,
}

impl PixelPost {
    /// The point to click now. A link can move until the click, so its point is
    /// resolved again right before it.
    fn prepare(&self, after_activation: bool) -> anyhow::Result<Aim> {
        let Some(PixelElementOrigin { element, label, .. }) = &self.origin else {
            return Ok(self.aim);
        };
        Dispatch::current().check()?;
        ensure_observed_identity(element)?;
        ensure_sheet_target(element)?;
        ensure_enabled(self.pid, element.as_ptr(), "AXPress", after_activation)?;
        let (wid, _) = self
            .aim
            .window
            .ok_or(LinkPointRefusal::WindowNotFound { window_id: 0 })?;
        let raw = element.as_ptr() as AXUIElementRef;
        Ok(unsafe {
            let center = crate::ax::bindings::element_screen_center(raw);
            resolve_live_link_point(raw, label, wid, center)
        }?)
    }

    /// Posts the click and returns the screen point clicked.
    fn deliver(self) -> anyhow::Result<(f64, f64)> {
        let Self {
            pid,
            route,
            pointer,
            count,
            prompt,
            ..
        } = self;
        // Foreground rung: front the exact window → HID click → restore the
        // prior front process. The HID tap has no pid addressing, so activation
        // must be proven (the window is AX-focused) or no input is sent.
        if let (PixelClickRoute::ForegroundHid, Some((wid, _))) = (route, self.aim.window) {
            let target = ForegroundTarget {
                pid,
                window: wid,
                hid: true,
                owner_verified: self.owner_verified,
            };
            return with_foreground(
                || ForegroundHold::acquire(target),
                |hold| {
                    let point = self.prepare(true)?.screen;
                    let modifiers: Vec<&str> = self.modifiers.iter().map(String::as_str).collect();
                    // The pointer stays at the target, as on Windows and X11,
                    // so apps that read the pointer when handling the event
                    // see it.
                    let unchecked = || Ok(());
                    hold.send(|| {
                        click_desktop(prompt, point, pointer, count, &modifiers, false, &unchecked)
                    })?;
                    Ok(point)
                },
            );
        }
        let aim = self.prepare(false)?;
        let delivery = match (route, aim.window) {
            (PixelClickRoute::BackgroundAppKitActivated, Some((wid, local))) => {
                use crate::input::appkit_activation::{click, hold_active};
                let height = crate::windows::window_bounds_by_id(wid)
                    .map(|bounds| bounds.height)
                    .ok_or_else(|| anyhow::anyhow!("window {wid} has no frame to click in"))?;
                let _lease = hold_active(pid, wid).map_err(|reason| anyhow::anyhow!(reason))?;
                click(pid, wid, aim.screen, local, height, count)?;
                return Ok(aim.screen);
            }
            (PixelClickRoute::BackgroundJavaAwt, _) => PidClick::JavaAwt,
            _ => PidClick::Background,
        };
        click_pid(pid, aim, pointer, count, delivery, &|| true)?;
        Ok(aim.screen)
    }
}

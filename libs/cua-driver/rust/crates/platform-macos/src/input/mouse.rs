// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Mouse event synthesis: PID-routed gestures through SLEventPostToPid
//! (SkyLight SPI), with the public CGEvent::post_to_pid as fallback for older
//! OS releases, and foreground gestures through the global HID queue.
//!
//! SLEventPostToPid goes through the IOHIDPostEvent path which:
//! - Triggers CGSTickleActivityMonitor (required for Catalyst / Chromium)
//! - Reaches Mac Catalyst windows that CGEventPostToPid misses

use core_graphics::{
    event::{CGEvent, CGEventFlags, CGEventType, CGMouseButton, EventField, ScrollEventUnit},
    event_source::CGEventSource,
    geometry::CGPoint,
};
use cua_driver_core::interactive_input::PointerButton;
use cua_driver_core::{desktop_state::Dispatch, pacing, security_prompt::PromptInput};
use foreign_types::ForeignType;
use std::sync::{Mutex, PoisonError};
use std::thread::sleep;
use std::time::{Duration, Instant};

use super::keyboard::{modifier_flags, with_global_modifier_keys};
use super::skylight::{set_integer_field, set_window_location};
use super::source::agent_event_source;
use super::strict_timer;

/// Bounds on the wait between a desktop click's warp and its press.
const WARP_SETTLE_CAP: Duration = Duration::from_millis(40);
const WARP_POLL: Duration = Duration::from_millis(2);
const WARP_TOLERANCE: f64 = 0.5;
/// Display-point tolerance for deciding whether the user moved the physical
/// mouse away from an injected action's target (matching Windows' ±2px check).
const CURSOR_RESTORE_TOLERANCE: f64 = 2.0;
/// Delay after a successful desktop click or scroll before restoring the
/// cursor so AppKit consumes the queued event first.
const CURSOR_RESTORE_SETTLE: Duration = Duration::from_millis(40);

/// What becomes of the hardware cursor after a click's events are posted. It is
/// never restored once the user has moved the physical mouse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorReturn {
    /// Leave it at the target.
    Leave,
    /// Restore it before returning, for a caller that keeps the target in
    /// front until then.
    Inline,
    /// Return at once and restore it [`CURSOR_RESTORE_SETTLE`] later.
    Deferred,
}

impl CursorReturn {
    /// `Deferred` on an isolated desktop, `Leave` in `--foreground` host mode.
    pub fn for_desktop() -> Self {
        if cua_driver_core::desktop_state::DesktopMode::foreground() {
            Self::Leave
        } else {
            Self::Deferred
        }
    }
}

/// The button a tool argument names.
pub fn button_named(name: &str) -> Option<PointerButton> {
    match name.to_lowercase().as_str() {
        "left" => Some(PointerButton::Left),
        "right" => Some(PointerButton::Right),
        "middle" => Some(PointerButton::Middle),
        _ => None,
    }
}

pub(super) fn cg_button(button: PointerButton) -> CGMouseButton {
    match button {
        PointerButton::Left => CGMouseButton::Left,
        PointerButton::Right => CGMouseButton::Right,
        PointerButton::Middle => CGMouseButton::Center,
    }
}

/// `kCGMouseEventButtonNumber`. It must match the button in the event type: a
/// right-down stamped 0 lands as a left click.
pub(super) fn button_number(button: PointerButton) -> i64 {
    match button {
        PointerButton::Left => 0,
        PointerButton::Right => 1,
        PointerButton::Middle => 2,
    }
}

pub(super) fn event_type(button: PointerButton, kind: PointerKind) -> CGEventType {
    use CGEventType::*;
    let [down, dragged, up] = match button {
        PointerButton::Left => [LeftMouseDown, LeftMouseDragged, LeftMouseUp],
        PointerButton::Right => [RightMouseDown, RightMouseDragged, RightMouseUp],
        PointerButton::Middle => [OtherMouseDown, OtherMouseDragged, OtherMouseUp],
    };
    match kind {
        PointerKind::Move => MouseMoved,
        PointerKind::Down => down,
        PointerKind::Dragged => dragged,
        PointerKind::Up => up,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PointerKind {
    Move,
    Down,
    Dragged,
    Up,
}

/// Where a pointer action lands: its screen point and, when the target window
/// is known, that window and the point inside it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Aim {
    pub screen: (f64, f64),
    pub window: Option<(u32, (f64, f64))>,
}

impl Aim {
    pub fn desktop(x: f64, y: f64) -> Self {
        Self {
            screen: (x, y),
            window: None,
        }
    }

    pub fn in_window(wid: u32, screen: (f64, f64), local: (f64, f64)) -> Self {
        Self {
            screen,
            window: Some((wid, local)),
        }
    }

    /// `screen` as a point of the window `wid`, which is at `bounds`.
    pub fn over(wid: u32, screen: (f64, f64), bounds: &crate::windows::WindowBounds) -> Self {
        Self::in_window(wid, screen, (screen.0 - bounds.x, screen.1 - bounds.y))
    }
}

/// The transport an event is handed to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PostRoute {
    SkyLight,
    PublicPid,
    Hid,
    /// Duplicate delivery: SkyLight, then the public API. An AppKit target
    /// receives both copies. Kept for the callers without a window.
    SkyLightAndPublic,
}

/// Post each event exactly once: through SkyLight `SLEventPostToPid`, or
/// through the public API only when the SPI is absent.
fn background_route() -> PostRoute {
    let available = super::skylight::is_available();
    #[cfg(test)]
    let available = post_sink::skylight_override().unwrap_or(available);
    if available {
        PostRoute::SkyLight
    } else {
        PostRoute::PublicPid
    }
}

/// Hand one stamped event to its transport.
fn dispatch_mouse_event(route: PostRoute, pid: i32, event: &CGEvent) {
    #[cfg(test)]
    if post_sink::record(route, pid, event) {
        return;
    }
    if matches!(route, PostRoute::SkyLight | PostRoute::SkyLightAndPublic) {
        super::skylight::post_to_pid(pid, event.as_ptr().cast());
    }
    match route {
        PostRoute::SkyLight => {}
        PostRoute::PublicPid | PostRoute::SkyLightAndPublic => event.post_to_pid(pid),
        PostRoute::Hid => event.post(core_graphics::event::CGEventTapLocation::HID),
    }
}

/// Invalidate the cached frontmost pid when a mutating pointer gesture returns
/// (including early exits after partial event posting).
struct InvalidateFrontmostOnDrop;

impl Drop for InvalidateFrontmostOnDrop {
    fn drop(&mut self) {
        crate::apps::invalidate_frontmost_pid_cache();
    }
}

/// Move the hardware cursor to `point`, and re-couple it to the mouse-delta
/// stream so a synthesized click hit-tests there, not at the old point.
fn warp_cursor(point: CGPoint) -> Result<(), core_graphics::base::CGError> {
    #[cfg(test)]
    if post_sink::record_warp(point) {
        return Ok(());
    }
    let warped = core_graphics::display::CGDisplay::warp_mouse_cursor_position(point);
    unsafe { CGAssociateMouseAndMouseCursorPosition(true) };
    warped
}

pub(super) fn mouse_event(
    source: &CGEventSource,
    button: PointerButton,
    kind: PointerKind,
    point: CGPoint,
) -> anyhow::Result<CGEvent> {
    let event_type = event_type(button, kind);
    CGEvent::new_mouse_event(source.clone(), event_type, point, cg_button(button))
        .map_err(|_| anyhow::anyhow!("CGEvent::new_mouse_event({event_type:?}) failed"))
}

/// Click at a screen point through the global HID queue, with physical
/// modifier transitions. The caller must guard the exact foreground window,
/// because this transport has no pid addressing.
///
/// `cursor_return` says whether and when the user's hardware cursor goes back.
/// `before_down` runs after the cursor warp settles, immediately before the
/// first mouse-down; an error from it cancels the click.
pub fn click_desktop(
    prompt: PromptInput,
    (x, y): (f64, f64),
    button: PointerButton,
    count: usize,
    modifiers: &[&str],
    cursor_return: CursorReturn,
    before_down: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    click_desktop_with_windows(
        prompt,
        (x, y),
        button,
        count,
        modifiers,
        cursor_return,
        before_down,
        None,
    )
}

/// Like [`click_desktop`], reusing `prechecked_windows` for prompt refusal when
/// the caller just captured a fresh all-layer on-screen window list in the same
/// call with no intervening sleep, warp, or event dispatch. Passing `None`
/// captures a fresh snapshot via [`crate::security_prompt::refuse_point`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn click_desktop_with_windows(
    prompt: PromptInput,
    (x, y): (f64, f64),
    button: PointerButton,
    count: usize,
    modifiers: &[&str],
    cursor_return: CursorReturn,
    before_down: &dyn Fn() -> anyhow::Result<()>,
    prechecked_windows: Option<&[crate::windows::WindowDescription]>,
) -> anyhow::Result<()> {
    match prechecked_windows {
        Some(windows) => crate::security_prompt::refuse_point_in(windows, prompt, x, y)?,
        None => crate::security_prompt::refuse_point(prompt, x, y)?,
    }
    let point = CGPoint::new(x, y);
    let source = agent_event_source()?;
    // Warp the REAL cursor to the point first (the macOS peer of Linux XTest's
    // pointer warp). A synthetic MouseMoved event does not relocate the hardware
    // cursor, and AppKit hit-tests some clicks against the actual cursor
    // position, so without the warp the down/up can miss the target. Desktop
    // scope is the foreground modality, so moving the visible cursor is expected.
    Dispatch::current().admit()?;
    let (prior, _) = warp_for_action(point, || {
        (cursor_return != CursorReturn::Leave)
            .then(|| {
                cursor_location_with(&source).ok_or_else(|| anyhow::anyhow!("CGEvent::new failed"))
            })
            .transpose()
    })?;
    // An isolated foreground step may need to restore another pointer.
    // A direct HID gesture uses the coordinates stamped on its own events.
    if !cua_driver_core::desktop_state::DesktopMode::foreground() {
        // A synchronous Quartz location read normally observes the warp at once,
        // so the press goes ahead on the first read at the target. A display that
        // updates the location later is polled up to the old 40 ms bound.
        let started = Instant::now();
        let _ = pacing::wait_until_stable(
            WARP_SETTLE_CAP,
            WARP_POLL,
            Duration::ZERO,
            || cursor_location_with(&source).is_some_and(|location| cursor_at(location, point)),
            || started.elapsed(),
            sleep,
        );
    }
    let _invalidate_frontmost = InvalidateFrontmostOnDrop;
    let result = with_global_modifier_keys(modifiers, |flags| {
        // The warp posts no mouse event, so a view that arms a control on
        // pointer movement (Blender's buttons, other hover-gated custom views)
        // never sees the pointer arrive and ignores the press. Post one
        // MouseMoved at the target first, as a physical mouse would, so AppKit
        // re-evaluates tracking areas there. With modifiers it follows the
        // physical modifier keys, so the modified mouseDown preserves the
        // existing selection.
        let moved = mouse_event(&source, PointerButton::Left, PointerKind::Move, point)?;
        moved.set_flags(flags);
        Dispatch::current().admit()?;
        dispatch_mouse_event(PostRoute::Hid, 0, &moved);
        strict_timer::wait(pacing::mouse_primer_settle());

        before_down()?;

        for click_state in 1..=count.max(1) {
            let [down, up] = [PointerKind::Down, PointerKind::Up].map(|kind| {
                let event = mouse_event(&source, button, kind, point)?;
                event.set_flags(flags);
                event.set_integer_value_field(
                    EventField::MOUSE_EVENT_CLICK_STATE,
                    click_state as i64,
                );
                anyhow::Ok(event)
            });
            let (down, up) = (down?, up?);
            Dispatch::current().admit()?;
            dispatch_mouse_event(PostRoute::Hid, 0, &down);
            strict_timer::wait(pacing::click_gap());
            dispatch_mouse_event(PostRoute::Hid, 0, &up);
            if click_state < count {
                strict_timer::wait(pacing::multi_click_gap());
            }
        }
        Ok(())
    });

    if let Some(prior) = prior {
        hand_back_cursor(prior, point, cursor_return, result.is_ok());
    }
    result
}

/// A cursor left at `injected` that goes back to `prior` at `due`, which also
/// identifies it.
struct PendingHandback {
    prior: CGPoint,
    injected: CGPoint,
    due: Instant,
}

/// Run `f` on the one pending handback. Its lock also covers every warp that
/// restores the cursor or starts an action, so those never interleave.
fn with_pending_handback<T>(f: impl FnOnce(&mut Option<PendingHandback>) -> T) -> T {
    static PENDING: Mutex<Option<PendingHandback>> = Mutex::new(None);
    #[cfg(test)]
    if post_sink::is_active() {
        return post_sink::with_pending_handback(f);
    }
    f(&mut PENDING.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Where the user had the cursor that is now at `current`: an action that starts
/// before the last one's handback inherits its prior position.
fn user_cursor(pending: &Option<PendingHandback>, current: CGPoint) -> CGPoint {
    match pending {
        Some(last) if cursor_still_at_injected_point(current, last.injected) => last.prior,
        _ => current,
    }
}

/// Warp the cursor to `point` for a new action, superseding a pending handback.
/// `current` reads the cursor if this action will hand it back; the position to
/// hand it back to is returned with the warp's result.
fn warp_for_action(
    point: CGPoint,
    current: impl FnOnce() -> anyhow::Result<Option<CGPoint>>,
) -> anyhow::Result<(Option<CGPoint>, Result<(), core_graphics::base::CGError>)> {
    with_pending_handback(|pending| {
        let prior = current()?.map(|current| user_cursor(pending, current));
        let warped = warp_cursor(point);
        if warped.is_ok() {
            *pending = None;
        }
        Ok((prior, warped))
    })
}

/// Hand the cursor back once the target has had time to consume the events
/// `posted` at `injected`. A cursor that was already there needs no handback.
fn hand_back_cursor(prior: CGPoint, injected: CGPoint, how: CursorReturn, posted: bool) {
    if cursor_at(prior, injected) {
        return;
    }
    if !posted {
        restore_cursor_if_unmoved(prior, injected);
        return;
    }
    let due = Instant::now() + CURSOR_RESTORE_SETTLE;
    with_pending_handback(|pending| {
        *pending = Some(PendingHandback {
            prior,
            injected,
            due,
        });
    });
    if how == CursorReturn::Deferred {
        // A capture belongs to its thread: another one would warp the real
        // cursor, so the test finishes the handback itself.
        #[cfg(test)]
        if post_sink::is_active() {
            return;
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn_blocking(move || finish_handback(due));
            return;
        }
    }
    finish_handback(due);
}

/// Wait until `due`, then restore the cursor unless that handback was superseded
/// or already finished.
fn finish_handback(due: Instant) {
    sleep(due.saturating_duration_since(Instant::now()));
    with_pending_handback(|pending| {
        if let Some(handback) = pending.take_if(|handback| handback.due == due) {
            restore_cursor_if_unmoved(handback.prior, handback.injected);
        }
    });
}

/// Finish a pending handback, if any, so the cursor reads where the user had it.
pub(crate) fn await_cursor_handback() {
    if let Some(due) = with_pending_handback(|pending| pending.as_ref().map(|last| last.due)) {
        finish_handback(due);
    }
}

fn cursor_location_with(source: &CGEventSource) -> Option<CGPoint> {
    #[cfg(test)]
    if let Some(simulated) = post_sink::cursor_override() {
        return simulated;
    }
    CGEvent::new(source.clone())
        .map(|event| event.location())
        .ok()
}

fn current_cursor_location() -> Option<CGPoint> {
    #[cfg(test)]
    if let Some(simulated) = post_sink::cursor_override() {
        return simulated;
    }
    let source = agent_event_source().ok()?;
    cursor_location_with(&source)
}

/// Capture the hardware cursor position on an isolated desktop so a
/// foreground/fallback pointer action can restore it afterwards. Returns
/// `None` in `--foreground` host mode.
fn saved_cursor() -> Option<CGPoint> {
    cua_driver_core::desktop_state::DesktopMode::prior(current_cursor_location)
}

fn cursor_still_at_injected_point(current: CGPoint, injected: CGPoint) -> bool {
    current.x.is_finite()
        && current.y.is_finite()
        && (current.x - injected.x).abs() <= CURSOR_RESTORE_TOLERANCE
        && (current.y - injected.y).abs() <= CURSOR_RESTORE_TOLERANCE
}

/// Restore the hardware cursor to `prior` when it is still near `injected`
/// (yielding if the user moved the physical mouse) and not already at `prior`.
fn restore_cursor_if_unmoved(prior: CGPoint, injected: CGPoint) -> bool {
    let Some(current) = current_cursor_location() else {
        return false;
    };
    if !cursor_still_at_injected_point(current, injected) {
        return false;
    }
    if cursor_at(current, prior) {
        return false;
    }
    let _ = warp_cursor(prior);
    true
}

fn cursor_at(location: CGPoint, target: CGPoint) -> bool {
    (location.x - target.x).abs() <= WARP_TOLERANCE
        && (location.y - target.y).abs() <= WARP_TOLERANCE
}

/// Move the real hardware cursor to a logical desktop point.
///
/// A warp alone posts no mouse event. AppKit then only re-evaluates tracking
/// areas when the pointer crosses into a different window, so a second warp
/// inside the same window never fires `mouseEntered`/`mouseMoved`, and
/// hover-revealed controls stay hidden. Follow the warp with a `MouseMoved`
/// at the same point through the HID tap, as a physical mouse would.
pub fn move_cursor_desktop(x: f64, y: f64) -> anyhow::Result<()> {
    let point = CGPoint::new(x, y);
    Dispatch::current().admit()?;
    let (_, warped) = warp_for_action(point, || Ok(None))?;
    announce_warp(point, warped)
}

/// Post the `MouseMoved` events that follow a successful warp to `point`.
fn announce_warp(
    point: CGPoint,
    warped: Result<(), core_graphics::base::CGError>,
) -> anyhow::Result<()> {
    warped.map_err(|error| anyhow::anyhow!("CGWarpMouseCursorPosition failed: {error:?}"))?;
    // Let WindowServer settle the warp first: a move posted in the same
    // instant was occasionally dropped (1 of 5 in the VM check). A second
    // move a moment later is harmless when the first one landed.
    for _ in 0..2 {
        sleep(Duration::from_millis(15));
        post_pointer_moved(point)?;
    }
    Ok(())
}

/// Post one `MouseMoved` at `point` through the global HID tap, so AppKit
/// re-evaluates tracking areas under the (already warped) pointer.
fn post_pointer_moved(point: CGPoint) -> anyhow::Result<()> {
    let moved = mouse_event(
        &agent_event_source()?,
        PointerButton::Left,
        PointerKind::Move,
        point,
    )?;
    dispatch_mouse_event(PostRoute::Hid, 0, &moved);
    Ok(())
}

/// Scroll the foreground desktop surface at a logical screen point through the
/// global HID queue. Mirrors computer-server's pynput wheel behavior while
/// preserving cua-driver's explicit direction/amount contract.
pub fn scroll_wheel_desktop(
    prompt: PromptInput,
    x: f64,
    y: f64,
    delta_y_per_tick: i32,
    delta_x_per_tick: i32,
    ticks: usize,
) -> anyhow::Result<()> {
    crate::security_prompt::refuse_point(prompt, x, y)?;
    let point = CGPoint::new(x, y);
    Dispatch::current().admit()?;
    let (prior, warped) = warp_for_action(point, || Ok(saved_cursor()))?;
    let result = (|| {
        announce_warp(point, warped)?;
        sleep(CURSOR_RESTORE_SETTLE);
        for tick in 0..ticks.max(1) {
            if tick != 0 {
                sleep(Duration::from_millis(30));
            }
            Dispatch::current().admit()?;
            // AppKit does not reliably consume synthetic LINE-unit events posted
            // through the global HID queue. pynput's proven macOS desktop path uses
            // PIXEL units, a null source, and scales each logical wheel notch to ten
            // pixels. Keep that exact controller convention instead of attaching
            // synthetic source state unrelated to the physical pointer we warped.
            let [wheel_y, wheel_x] =
                [delta_y_per_tick, delta_x_per_tick].map(|delta| (delta / 12).clamp(-100, 100));
            let event = agent_event(unsafe {
                CGEventCreateScrollWheelEvent2(
                    std::ptr::null_mut(),
                    ScrollEventUnit::PIXEL,
                    2,
                    wheel_y,
                    wheel_x,
                    0,
                )
            })
            .ok_or_else(|| anyhow::anyhow!("CGEventCreateScrollWheelEvent2 failed"))?;
            dispatch_mouse_event(PostRoute::Hid, 0, &event);
        }
        Ok(())
    })();
    if let Some(prior) = prior {
        hand_back_cursor(prior, point, CursorReturn::Deferred, result.is_ok());
    }
    result
}

/// Own a created event and mark it as the driver's.
fn agent_event(created: core_graphics::sys::CGEventRef) -> Option<CGEvent> {
    if created.is_null() {
        return None;
    }
    let event = unsafe { CGEvent::from_ptr(created) };
    super::source::stamp_agent_event(&event);
    Some(event)
}

extern "C" {
    /// Quartz's non-variadic scroll-event constructor. The public desktop
    /// path intentionally passes a null source to match real mouse-controller
    /// libraries such as pynput.
    fn CGEventCreateScrollWheelEvent2(
        source: core_graphics::sys::CGEventSourceRef,
        units: core_graphics::event::CGScrollEventUnit,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> core_graphics::sys::CGEventRef;

    fn CGAssociateMouseAndMouseCursorPosition(connected: bool) -> i32;

    /// Quartz mouse constructor with a null source, matching established
    /// foreground controller libraries and the global scroll path above.
    fn CGEventCreateMouseEvent(
        source: core_graphics::sys::CGEventSourceRef,
        event_type: CGEventType,
        point: CGPoint,
        button: CGMouseButton,
    ) -> core_graphics::sys::CGEventRef;

    /// `void CGEventSetLocation(CGEventRef event, CGPoint location)`.
    ///
    /// `CGPoint { double x, double y }` is classified as two FP eightbytes on
    /// arm64 / x86-64, so passing the two doubles as separate args is
    /// ABI-identical to passing the struct by value — the same trick the
    /// SkyLight bridge uses for `CGEventSetWindowLocation`.
    fn CGEventSetLocation(event: *mut std::ffi::c_void, x: f64, y: f64);
}

/// Prepare a raw background pixel click by making the target window AppKit-key
/// without raising or restacking it and without taking key status from the
/// user's window. Callers re-pin their cursor overlay after this returns, then
/// post the click sequence.
///
/// Returns whether the private focus-without-raise recipe succeeded. Event
/// posting remains best-effort when the private APIs are unavailable.
pub fn prepare_background_pixel_click(pid: i32, wid: u32) -> bool {
    prepare_background_pixel_click_with_focus(pid, wid, None, false, None).0
}

fn prepare_background_pixel_click_inner(
    (pid, wid): (i32, u32),
    known_front: Option<Option<i32>>,
    target_owner_verified: bool,
    key_focus_pid: impl FnOnce() -> Option<i32>,
    front_process_matches: impl FnOnce() -> Option<bool>,
    focused_window_id: impl FnOnce() -> Option<u32>,
    activate: impl FnOnce() -> bool,
) -> bool {
    // When the caller already observed that another process (or no process) is
    // frontmost, the target cannot already hold both WindowServer and AX focus.
    let front_could_match = match known_front {
        Some(Some(front)) => front == pid,
        Some(None) => false,
        None => true,
    };
    let already_focused = front_could_match
        && key_focus_pid() == Some(pid)
        && ((known_front == Some(Some(pid)) && target_owner_verified)
            || front_process_matches() == Some(true))
        && focused_window_id() == Some(wid);
    if already_focused {
        return false;
    }
    activate()
}

/// Like [`prepare_background_pixel_click`], reusing `known_front` (from a
/// request-scoped `ActionWindowSnapshot`), `target_owner_verified` (whether
/// this request already verified `wid` belongs to `pid`), and an optional
/// `known_focused_window` (only when the desktop observer is connected and
/// `epoch` has not changed since it was observed). Whenever the target could
/// be frontmost, `key_focus_pid()` is still queried live so non-activating
/// panels or split key focus are never missed.
///
/// Returns `(activated, target_psn)` so the caller can reuse `target_psn` when
/// sending the matching defocus record during restore.
pub(crate) fn prepare_background_pixel_click_with_focus(
    pid: i32,
    wid: u32,
    known_front: Option<Option<i32>>,
    target_owner_verified: bool,
    known_focused_window: Option<u32>,
) -> (bool, Option<super::skylight::WindowPsn>) {
    let mut target_psn = None;
    let activated = prepare_background_pixel_click_inner(
        (pid, wid),
        known_front,
        target_owner_verified,
        super::skylight::key_focus_pid,
        || super::skylight::front_process_matches(pid, wid),
        || {
            known_focused_window
                .or_else(|| crate::ax::bindings::focused_window_id_of_pid(pid).map(|w| w.own))
        },
        || {
            // Post only the focus record to the target. The defocus record to the
            // current front process made the user's key window resign key, and
            // re-activating that process afterwards did not make the window key
            // again, so the user's typing was dropped until they clicked it.
            // AppKit updates its active/key-window routing before the mouseMoved
            // + primer + target stream arrives.
            target_psn = super::skylight::activate_without_raise_settled(
                pid,
                wid,
                Duration::from_millis(50),
            );
            target_psn.is_some()
        },
    );
    (activated, target_psn)
}

/// The window-routing fields of an event posted to a pid.
#[derive(Clone, Copy)]
pub(super) struct WindowStamp {
    pub(super) wid: u32,
    /// The `CGEventSetWindowLocation` point.
    pub(super) location: (f64, f64),
    /// Field 58: one ID across a gesture, so WindowServer and Chromium
    /// coalesce its events.
    pub(super) gesture: i64,
    /// Field 1, `kCGMouseEventClickState`.
    pub(super) click_state: i64,
    /// Field 3, `kCGMouseEventButtonNumber`.
    pub(super) button: i64,
    /// Field 7: 3 (`NSEventSubtypeTouch`) for clicks, 0 for plain mouse events.
    pub(super) subtype: i64,
}

/// Address `event` to `wid` at `location` inside it. Without a window number
/// WindowServer hit-tests the screen point, which skips windows that are not
/// key, so a backgrounded `NSView` never saw the press.
fn stamp_window(event: &CGEvent, wid: u32, (x, y): (f64, f64)) {
    let event = event.as_ptr().cast();
    set_window_location(event, x, y);
    // windowNumber, kCGMouseEventWindowUnderMousePointer and
    // ...ThatCanHandleThisEvent.
    for field in [51, 91, 92] {
        set_integer_field(event, field, wid.into());
    }
}

/// Stamp `event` and post it to `pid` over `route`.
fn post_stamped(route: PostRoute, pid: i32, event: &CGEvent, stamp: Option<WindowStamp>) {
    let set = |field, value| set_integer_field(event.as_ptr().cast(), field, value);
    if let Some(stamp) = stamp {
        stamp_window(event, stamp.wid, stamp.location);
        set(1, stamp.click_state);
        set(3, stamp.button);
        set(7, stamp.subtype);
        set(58, stamp.gesture);
    }
    // Chromium's synthetic-event filter checks for the target pid here.
    set(40, pid.into());
    dispatch_mouse_event(route, pid, event);
}

/// Post an event an interactive session built to its window, through both
/// transports.
pub(super) fn post_mouse_event(pid: i32, event: &CGEvent, stamp: WindowStamp) {
    post_stamped(PostRoute::SkyLightAndPublic, pid, event, Some(stamp));
}

/// An ID for one gesture's events (see [`WindowStamp::gesture`]).
fn gesture_id() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos()
        .into()
}

/// One event of a PID-routed gesture.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PointerStep {
    kind: PointerKind,
    /// The event location, on screen.
    point: (f64, f64),
    /// The window-local point, as WindowServer stamps a real click.
    local: (f64, f64),
    click_state: i64,
    /// Field 0, the gesture phase of the Chromium recipe: move 2, primer down
    /// 1, primer up 2, target 3. 0 leaves the field alone.
    phase: i64,
    subtype: i64,
    delay_after_ms: u64,
}

const OFF_SCREEN: (f64, f64) = (-1.0, -1.0);
/// The off-screen primer's stamp where the stamp is window-local. (-1, -1)
/// there is the window's own corner, on the resize edge of a resizable
/// window, and AppKit replays a press on that edge to the view the target
/// click reached about half a second later (#8725). No window edge reaches
/// this far.
const PRIMER_WINDOW_LOCAL: (f64, f64) = (-10_000.0, -10_000.0);
/// Settle after the stamped `mouseMoved`, so the target updates its cursor
/// state before the primer (Swift `MouseInput.swift`, v0.1: "one frame+ after
/// mouseMoved"). Not bisected.
const CHROMIUM_MOVE_SETTLE_MS: u64 = 15;
/// Gap between the off-screen primer and the target pair, so Chromium sees
/// two gestures rather than one run-on (Swift `MouseInput.swift`, v0.1:
/// "≥1 frame"). The bound is one frame; this keeps Swift's margin, since it
/// was never bisected on Chrome, Electron and GPUI.
const CHROMIUM_PRIMER_GAP_MS: u64 = 100;

impl PointerStep {
    /// The stamped move and the off-screen down/up at (-1, -1) that satisfies
    /// Chromium's user-activation gate without hitting any DOM element.
    /// `primer_local` is the primer pair's `CGEventSetWindowLocation` stamp
    /// ([`PRIMER_WINDOW_LOCAL`] where the stamp is window-local, [`OFF_SCREEN`]
    /// where it is a screen point).
    fn chromium_primer(
        point: (f64, f64),
        local: (f64, f64),
        primer_local: (f64, f64),
    ) -> [Self; 3] {
        let step = |kind, point, local, click_state, phase, delay_after_ms| Self {
            kind,
            point,
            local,
            click_state,
            phase,
            subtype: 3,
            delay_after_ms,
        };
        use PointerKind::*;
        [
            step(Move, point, local, 0, 2, CHROMIUM_MOVE_SETTLE_MS),
            step(Down, OFF_SCREEN, primer_local, 1, 1, 1),
            step(Up, OFF_SCREEN, primer_local, 1, 2, CHROMIUM_PRIMER_GAP_MS),
        ]
    }

    /// Moves and off-screen primers are left-button events, whatever button
    /// the gesture itself uses.
    fn is_primer(&self) -> bool {
        self.kind == PointerKind::Move || self.point == OFF_SCREEN
    }
}

/// What a PID-routed click's plan depends on besides its target.
#[derive(Clone, Copy)]
struct ClickRecipe {
    /// Send the off-screen activation primer of the Chromium recipe.
    primer: bool,
    /// Stamp the gesture phases.
    phases: bool,
    subtype: i64,
    settle_ms: u64,
    hold_ms: u64,
    gap_ms: u64,
}

impl ClickRecipe {
    /// The Chromium-compatible background left click.
    const CHROMIUM: Self = Self {
        primer: true,
        phases: true,
        subtype: 3,
        settle_ms: CHROMIUM_MOVE_SETTLE_MS,
        hold_ms: 1,
        gap_ms: 80,
    };

    /// A mouse's pacing. An NSButton's mouseDown enters a modal tracking loop
    /// that polls for the matching mouseUp, and too short a hold can race its
    /// first poll and drop the click.
    fn mouse(phases: bool, subtype: i64) -> Self {
        let ms = |duration: Duration| duration.as_millis() as u64;
        Self {
            primer: false,
            phases,
            subtype,
            settle_ms: ms(pacing::mouse_primer_settle()),
            hold_ms: ms(pacing::click_gap()),
            gap_ms: ms(pacing::multi_click_gap()),
        }
    }
}

/// The events of a PID-routed click: a leading `mouseMoved` at the target, then
/// `count` down/up pairs. AppKit hit-tests a press against the cursor-tracking
/// state the window last saw, so without the move a synthetic mouseDown on a
/// backgrounded control lands "outside" it and is silently ignored.
fn click_plan(
    point: (f64, f64),
    local: (f64, f64),
    count: usize,
    recipe: ClickRecipe,
) -> Vec<PointerStep> {
    let phase = |phase| if recipe.phases { phase } else { 0 };
    let step = |kind, click_state, phase, delay_after_ms| PointerStep {
        kind,
        point,
        local,
        click_state,
        phase,
        subtype: recipe.subtype,
        delay_after_ms,
    };
    let (mut steps, count) = if recipe.primer {
        let primer = PointerStep::chromium_primer(point, local, PRIMER_WINDOW_LOCAL);
        (primer.to_vec(), count.clamp(1, 2))
    } else {
        let settled = step(PointerKind::Move, 0, phase(2), recipe.settle_ms);
        (vec![settled], count.max(1))
    };
    for pair in 1..=count {
        let gap = if pair < count { recipe.gap_ms } else { 0 };
        steps.push(step(
            PointerKind::Down,
            pair as i64,
            phase(3),
            recipe.hold_ms,
        ));
        steps.push(step(PointerKind::Up, pair as i64, phase(3), gap));
    }
    steps
}

/// The index of the first button event at the target point; everything before
/// it only primes the target.
fn first_target_down(steps: &[PointerStep]) -> Option<usize> {
    steps
        .iter()
        .position(|step| step.kind == PointerKind::Down && !step.is_primer())
}

/// One PID-routed gesture being posted.
struct Gesture {
    source: CGEventSource,
    route: PostRoute,
    pid: i32,
    wid: Option<u32>,
    button: PointerButton,
    flags: CGEventFlags,
    id: i64,
}

impl Gesture {
    fn post(&self, step: &PointerStep) -> anyhow::Result<()> {
        let button = if step.is_primer() {
            PointerButton::Left
        } else {
            self.button
        };
        let event = mouse_event(
            &self.source,
            button,
            step.kind,
            CGPoint::new(step.point.0, step.point.1),
        )?;
        // An event made from the HID-state source otherwise keeps whatever
        // modifiers the HID state holds, so a held or stuck Control would turn
        // a background click into a Control-click (a context menu).
        event.set_flags(self.flags);
        if step.phase != 0 {
            set_integer_field(event.as_ptr().cast(), 0, step.phase);
        }
        let stamp = self.wid.map(|wid| WindowStamp {
            wid,
            location: step.local,
            gesture: self.id,
            click_state: step.click_state,
            button: button_number(button),
            subtype: step.subtype,
        });
        post_stamped(self.route, self.pid, &event, stamp);
        Ok(())
    }
}

/// How a click posted to a pid must be delivered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PidClick {
    /// Background click: leading `mouseMoved`, the off-screen `(-1, -1)`
    /// activation primer, then the target down/up pairs. Every pid-routed
    /// background click gets the primer, not only Chromium: an unfocused
    /// WebKit, Tauri or AppKit window otherwise treats the first click as
    /// focus-only and swallows it. The primer is harmless to apps that do not
    /// need it, and no process classification can decide it reliably (a
    /// launching app has not loaded its framework yet).
    Background,
    /// The target reads delivered `NSEvent` coordinates (Java AWT/Swing), and
    /// takes neither Chromium's activation primer nor its 1 ms tap.
    JavaAwt,
    /// The window was already brought forward: one public pid post per event.
    Foreground,
}

impl PidClick {
    pub fn routed(foreground: bool) -> Self {
        if foreground {
            Self::Foreground
        } else {
            Self::Background
        }
    }
}

/// Click at `aim`, posted to `pid`.
///
/// `still_target` is asked once more after the cursor primers settle, right
/// before the target mouse-down. Returns `Ok(false)`, with no button event at
/// the target point, when it answers no, so a hover change during priming
/// cannot turn the click onto whatever replaced the target.
pub fn click_pid(
    pid: i32,
    aim: Aim,
    button: PointerButton,
    count: usize,
    delivery: PidClick,
    still_target: &dyn Fn() -> bool,
) -> anyhow::Result<bool> {
    let (route, recipe, count) = match (button, aim.window, delivery) {
        (PointerButton::Left, None, _) => (
            PostRoute::SkyLightAndPublic,
            ClickRecipe::mouse(false, 3),
            count,
        ),
        (PointerButton::Left, _, PidClick::Foreground) => {
            (PostRoute::PublicPid, ClickRecipe::mouse(false, 3), count)
        }
        (PointerButton::Left, _, PidClick::JavaAwt) => {
            (background_route(), ClickRecipe::mouse(true, 0), count)
        }
        (PointerButton::Left, _, PidClick::Background) => {
            (background_route(), ClickRecipe::CHROMIUM, count)
        }
        (PointerButton::Right, _, PidClick::JavaAwt) => {
            (background_route(), ClickRecipe::mouse(false, 0), 1)
        }
        // Posting a right click through both transports delivered it to an
        // AppKit view twice: down, down, up, up (#4679).
        _ => (background_route(), ClickRecipe::mouse(false, 3), 1),
    };
    let (wid, local) = aim.window.unzip();
    let steps = click_plan(aim.screen, local.unwrap_or(aim.screen), count, recipe);
    let target = first_target_down(&steps);
    let gesture = Gesture {
        source: agent_event_source()?,
        route,
        pid,
        wid,
        button,
        flags: CGEventFlags::CGEventFlagNull,
        id: gesture_id(),
    };
    let _invalidate_frontmost = InvalidateFrontmostOnDrop;
    for (index, step) in steps.iter().enumerate() {
        if Some(index) == target && !still_target() {
            return Ok(false);
        }
        if step.kind != PointerKind::Up {
            Dispatch::current().admit()?;
        }
        gesture.post(step)?;
        strict_timer::wait(Duration::from_millis(step.delay_after_ms));
    }
    Ok(true)
}

/// A press-drag-release from one point to another.
#[derive(Clone, Copy)]
pub struct Drag<'a> {
    pub from: Aim,
    pub to: Aim,
    pub duration_ms: u64,
    pub steps: usize,
    pub modifiers: &'a [&'a str],
    pub button: PointerButton,
}

/// The point `t` of the way from `from` to `to`.
fn between(from: (f64, f64), to: (f64, f64), t: f64) -> (f64, f64) {
    (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t)
}

/// Whether the background drag stamps the window-local point as its
/// `CGEventSetWindowLocation` (macOS 27+) rather than the screen point. On
/// macOS 27 a screen-point stamp arrives as `locationInWindow == (screen_x,
/// height - screen_y)`, so the drag lands shifted by the window's origin.
fn window_location_is_window_local() -> bool {
    crate::tools::macos_product_version()
        .and_then(|version| version.split('.').next()?.parse::<u32>().ok())
        .is_some_and(|major| major >= 27)
}

/// How a background drag gesture ended.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BackgroundDragOutcome {
    /// No drag-and-drop session showed; every planned event was posted and
    /// the release landed on the drop point.
    Completed,
    /// A drag-and-drop session started during the path. The gesture went
    /// straight to the drop point and held it there; `ended` says whether the
    /// session closed (and so dropped there) before the hold ran out.
    DragSession { ended: bool },
}

/// How long a background drag holds the drop point waiting for a
/// drag-and-drop session to end, and how often it repeats the drag there.
/// AppKit ends a session started by window-routed events on its own within a
/// few hundred milliseconds, dropping at the last dragged point.
const DRAG_SESSION_HOLD: Duration = Duration::from_millis(1500);
const DRAG_SESSION_TICK: Duration = Duration::from_millis(16);
/// How often a background drag looks for a drag-and-drop session while it
/// waits between path steps.
const DRAG_SESSION_POLL: Duration = Duration::from_millis(4);

/// The complete background drag gesture, as data.
///
/// The Chromium primer, then one down, `steps` interpolated drags and one up.
/// Every event is posted exactly once. `window_origin` is the window's screen
/// origin on macOS 27+, which reads the location stamp as window-local (giving
/// the primer pair [`PRIMER_WINDOW_LOCAL`]), and `None` before, which reads it
/// as the screen point.
fn background_drag_plan(
    from: (f64, f64),
    to: (f64, f64),
    steps: usize,
    duration_ms: u64,
    window_origin: Option<(f64, f64)>,
) -> Vec<PointerStep> {
    let steps = steps.max(1);
    let step_delay_ms = duration_ms / steps as u64;
    let (origin, primer_local) = match window_origin {
        Some(origin) => (origin, PRIMER_WINDOW_LOCAL),
        None => ((0.0, 0.0), OFF_SCREEN),
    };
    let local = |(x, y): (f64, f64)| (x - origin.0, y - origin.1);
    // A plain mouse drag (subtype 0), like the foreground drag.
    let step = |kind, point, delay_after_ms| PointerStep {
        kind,
        point,
        local: local(point),
        click_state: 1,
        phase: 3,
        subtype: 0,
        delay_after_ms,
    };
    let mut plan = PointerStep::chromium_primer(from, local(from), primer_local).to_vec();
    // A short hold before the first drag lets drag sources (NSTableView,
    // Chromium pointer capture) arm their tracking.
    plan.push(step(PointerKind::Down, from, 30));
    for i in 1..=steps {
        // The last drag lands on the drop point; give the target one
        // run-loop turn to process it before the release.
        let delay = step_delay_ms.max(if i == steps { 50 } else { 0 });
        let point = between(from, to, i as f64 / steps as f64);
        plan.push(step(PointerKind::Dragged, point, delay));
    }
    plan.push(step(PointerKind::Up, to, 100));
    plan
}

/// Background press-drag-release addressed to one window of `pid`.
///
/// This is the background click route stretched over a gesture. The hardware
/// pointer is never warped and nothing is posted to the global HID tap, so the
/// user's pointer, frontmost app and window order stay as they were. The caller
/// makes the window AppKit-key without raising it first
/// ([`prepare_background_pixel_click`]).
///
/// `observe` gets every pointer position dispatched, so the cursor overlay
/// follows the actual path. `session_open` runs after each drag step and
/// reports whether a system drag-and-drop session is showing (the drag tool
/// watches for its drag image). AppKit ends such a session on its own soon
/// after it starts, dropping at the last point it was dragged to. So once a
/// session shows, the rest of the path is skipped: the gesture moves straight
/// to the drop point and repeats the drag there until the session ends or
/// [`DRAG_SESSION_HOLD`] runs out, then releases at the drop point.
pub fn drag_background(
    pid: i32,
    drag: Drag<'_>,
    mut observe: impl FnMut(f64, f64),
    mut session_open: impl FnMut() -> bool,
) -> anyhow::Result<BackgroundDragOutcome> {
    let (from, to) = (drag.from.screen, drag.to.screen);
    let (wid, local) = drag.from.window.ok_or_else(|| {
        anyhow::anyhow!("a background drag needs the exact target window (window_id)")
    })?;
    let window_origin =
        window_location_is_window_local().then_some((from.0 - local.0, from.1 - local.1));
    let gesture = Gesture {
        source: agent_event_source()?,
        route: background_route(),
        pid,
        wid: Some(wid),
        button: drag.button,
        flags: modifier_flags(drag.modifiers),
        id: gesture_id(),
    };
    let plan = background_drag_plan(from, to, drag.steps, drag.duration_ms, window_origin);
    let drop_point = *plan
        .iter()
        .rfind(|step| step.kind == PointerKind::Dragged)
        .expect("a drag has at least one step");
    let _invalidate_frontmost = InvalidateFrontmostOnDrop;
    let mut session: Option<bool> = None;
    for step in plan {
        if session.is_some() && step.kind == PointerKind::Dragged {
            continue;
        }
        gesture.post(&step)?;
        if !step.is_primer() && step.kind != PointerKind::Up {
            observe(step.point.0, step.point.1);
        }
        let delay = Duration::from_millis(step.delay_after_ms);
        if step.kind != PointerKind::Dragged {
            sleep(delay);
            continue;
        }
        // A session can start and end within one step's delay, dropping
        // wherever the path stands then, so look for it in short slices.
        let step_end = Instant::now() + delay;
        let mut open = session_open();
        while !open && Instant::now() < step_end {
            let left = step_end.saturating_duration_since(Instant::now());
            sleep(left.min(DRAG_SESSION_POLL));
            open = session_open();
        }
        if open {
            // Hold the drop point until the session ends there.
            observe(to.0, to.1);
            let deadline = Instant::now() + DRAG_SESSION_HOLD;
            let mut ended = false;
            while !ended && Instant::now() < deadline {
                gesture.post(&drop_point)?;
                sleep(DRAG_SESSION_TICK);
                ended = !session_open();
            }
            session = Some(ended);
        }
    }
    Ok(match session {
        Some(ended) => BackgroundDragOutcome::DragSession { ended },
        None => BackgroundDragOutcome::Completed,
    })
}

/// Drag through the global HID queue without warping the hardware cursor.
///
/// When targeting a window, the caller has already activated and focused it
/// via `with_foreground_hid_activation`, so every event is posted unstamped in
/// screen space through `PostRoute::Hid` (`pid = 0`). Calling
/// `CGDisplayWarpMouseCursorPosition` during a drag suppresses motion deltas on
/// physical displays and misplaces the cursor on off-console/headless macOS
/// WindowServer sessions; instead, a leading `MouseMoved` event followed by a
/// settle positions the pointer before press, and each `Dragged` event carries
/// per-step integer `MOUSE_EVENT_DELTA_X`/`MOUSE_EVENT_DELTA_Y` values.
/// `observe` gets every pointer position, so the cursor overlay follows the
/// same path and cadence.
pub fn drag_foreground(
    prompt: PromptInput,
    _pid: i32,
    drag: Drag<'_>,
    mut observe: impl FnMut(f64, f64),
) -> anyhow::Result<()> {
    let (from, to) = (drag.from.screen, drag.to.screen);
    // The drag presses at its start and releases at its end; either landing
    // on a prompt would answer it.
    crate::security_prompt::refuse_points(prompt, &[from, to])?;
    let step_delay = Duration::from_millis(drag.duration_ms / drag.steps.max(1) as u64);

    let _invalidate_frontmost = InvalidateFrontmostOnDrop;
    with_global_modifier_keys(drag.modifiers, |flags| {
        let dispatch = Dispatch::current();
        play_drag(
            foreground_drag_events(from, to, drag.steps),
            || dispatch.admit(),
            |spec| {
                let point = CGPoint::new(spec.point.0, spec.point.1);
                if spec.kind == PointerKind::Up {
                    sleep(Duration::from_millis(50));
                }
                let (button, click_state) = match spec.kind {
                    PointerKind::Move => (PointerButton::Left, 0),
                    _ => (drag.button, 1),
                };
                let event =
                    global_mouse_event(event_type(button, spec.kind), point, cg_button(button))?;
                event.set_flags(flags);
                event.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, click_state);
                if spec.kind == PointerKind::Dragged {
                    event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_X, spec.delta.0);
                    event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y, spec.delta.1);
                }
                dispatch_mouse_event(PostRoute::Hid, 0, &event);
                Ok(())
            },
            |spec| match spec.kind {
                PointerKind::Move => {
                    sleep(pacing::mouse_primer_settle().max(Duration::from_millis(40)));
                }
                PointerKind::Down => {
                    observe(spec.point.0, spec.point.1);
                    sleep(Duration::from_millis(16));
                }
                PointerKind::Dragged => {
                    observe(spec.point.0, spec.point.1);
                    sleep(step_delay);
                }
                PointerKind::Up => {}
            },
        )
    })?;
    // The foreground wrapper restores the previous app immediately after this
    // function returns. Let the target's run loop consume the queued HID
    // gesture, including pointer-capture release, before that restore happens.
    sleep(Duration::from_millis(100));
    Ok(())
}

/// [`drag_foreground`] that, on an isolated desktop, hands the hardware pointer
/// back unless the user moved it. `await_drop` runs after a completed gesture
/// while the pointer is still on the drop point, and is told whether the
/// pointer will be handed back.
pub(crate) fn drag_foreground_restoring_cursor(
    prompt: PromptInput,
    pid: i32,
    drag: Drag<'_>,
    mut observe: impl FnMut(f64, f64),
    await_drop: impl FnOnce(bool),
) -> anyhow::Result<()> {
    let cursor = with_pending_handback(|pending| {
        let cursor = saved_cursor().map(|start| (user_cursor(pending, start), start));
        *pending = None;
        cursor
    });
    let mut last = drag.from.screen;
    let result = drag_foreground(prompt, pid, drag, |x, y| {
        last = (x, y);
        observe(x, y);
    });
    if result.is_ok() {
        await_drop(cursor.is_some());
    }
    if let Some((prior, start)) = cursor {
        // A drag refused before it moved leaves the cursor at `start`, where a
        // superseded handback may have found it.
        let _ = restore_cursor_if_unmoved(prior, CGPoint::new(last.0, last.1))
            || restore_cursor_if_unmoved(prior, start);
    }
    result
}

#[derive(Clone, Copy, Debug)]
struct ForegroundDragEvent {
    kind: PointerKind,
    point: (f64, f64),
    delta: (i64, i64),
}

/// Once down is posted, an error, unwind or revoked lease still owes
/// one up at the last accepted position, never at the requested destination.
fn play_drag(
    events: Vec<ForegroundDragEvent>,
    mut admit: impl FnMut() -> anyhow::Result<()>,
    post: impl FnMut(ForegroundDragEvent) -> anyhow::Result<()>,
    mut after: impl FnMut(ForegroundDragEvent),
) -> anyhow::Result<()> {
    struct Button<F: FnMut(ForegroundDragEvent) -> anyhow::Result<()>> {
        held: Option<ForegroundDragEvent>,
        post: F,
    }
    impl<F: FnMut(ForegroundDragEvent) -> anyhow::Result<()>> Drop for Button<F> {
        fn drop(&mut self) {
            if let Some(last) = self.held {
                let _ = (self.post)(ForegroundDragEvent {
                    kind: PointerKind::Up,
                    delta: (0, 0),
                    ..last
                });
            }
        }
    }
    let mut button = Button { held: None, post };
    for spec in events {
        if spec.kind != PointerKind::Up {
            admit()?;
        }
        (button.post)(spec)?;
        button.held = matches!(spec.kind, PointerKind::Down | PointerKind::Dragged).then_some(spec);
        after(spec);
    }
    Ok(())
}

fn foreground_drag_events(
    from: (f64, f64),
    to: (f64, f64),
    steps: usize,
) -> Vec<ForegroundDragEvent> {
    let steps = steps.max(1);
    let mut events = vec![
        ForegroundDragEvent {
            kind: PointerKind::Move,
            point: from,
            delta: (0, 0),
        },
        ForegroundDragEvent {
            kind: PointerKind::Down,
            point: from,
            delta: (0, 0),
        },
    ];
    let mut prev = (from.0.round() as i64, from.1.round() as i64);
    for i in 1..=steps {
        let point = between(from, to, i as f64 / steps as f64);
        let cur = (point.0.round() as i64, point.1.round() as i64);
        let delta = (cur.0.saturating_sub(prev.0), cur.1.saturating_sub(prev.1));
        prev = cur;
        events.push(ForegroundDragEvent {
            kind: PointerKind::Dragged,
            point,
            delta,
        });
    }
    events.push(ForegroundDragEvent {
        kind: PointerKind::Up,
        point: to,
        delta: (0, 0),
    });
    events
}

/// A mouse event with a null source, as macOS's established global
/// mouse-controller path makes them. WindowServer then carries the
/// pressed-button state from the down through every dragged event instead of
/// treating each event as an independent HIDSystemState snapshot.
fn global_mouse_event(
    event_type: CGEventType,
    point: CGPoint,
    button: CGMouseButton,
) -> anyhow::Result<CGEvent> {
    agent_event(unsafe { CGEventCreateMouseEvent(std::ptr::null_mut(), event_type, point, button) })
        .ok_or_else(|| anyhow::anyhow!("CGEventCreateMouseEvent({event_type:?}) failed"))
}

/// Synthesize a targeted mouse-wheel scroll at `aim`, posted to `pid`.
///
/// Unlike the keystroke path (PageDown / arrow keys), which only ever drives
/// the *focused* / page scroller, a real wheel event is hit-tested by the
/// renderer at the cursor point: whatever element sits there receives the
/// scroll. That is the only way to scroll a nested `overflow:auto` div that has
/// no `tabindex` and therefore can never take keyboard focus (verified no-op
/// via keystrokes on WKWebView's inner `scroll-tall` and WebView2).
///
/// Sign convention (macOS): a POSITIVE `delta_y_per_tick` scrolls the content
/// toward the top (reveals content ABOVE); NEGATIVE reveals content BELOW.
/// POSITIVE `delta_x_per_tick` reveals content to the LEFT; NEGATIVE to the
/// RIGHT. The direction→delta mapping lives in the `scroll` tool.
///
/// `ticks` discrete wheel events are posted (one per notch), mirroring the
/// keystroke path's `amount` repetitions, each separated by a short gap so the
/// renderer animates per-notch instead of coalescing into a single jump.
pub fn scroll_wheel_at(
    pid: i32,
    aim: Aim,
    delta_y_per_tick: i32,
    delta_x_per_tick: i32,
    ticks: usize,
) -> anyhow::Result<()> {
    let (x, y) = aim.screen;
    let source = agent_event_source()?;
    // Prime AppKit/WebKit's tracking state at the target before the wheel
    // gesture. Background windows can retain a stale hit-test location; a
    // nested overflow scroller then receives the wheel nowhere even though
    // the event is successfully posted to the target pid.
    Dispatch::current().admit()?;
    let moved = mouse_event(
        &source,
        PointerButton::Left,
        PointerKind::Move,
        CGPoint::new(x, y),
    )?;
    let stamp = aim.window.map(|(wid, location)| WindowStamp {
        wid,
        location,
        gesture: gesture_id(),
        click_state: 0,
        button: 0,
        subtype: 3,
    });
    post_stamped(PostRoute::SkyLightAndPublic, pid, &moved, stamp);
    sleep(pacing::mouse_primer_settle());

    for tick in 0..ticks.max(1) {
        if tick != 0 {
            sleep(Duration::from_millis(30));
        }
        Dispatch::current().admit()?;
        // wheel_count = 2 → both axes carried (vertical = wheel1/axis-1,
        // horizontal = wheel2/axis-2). Convert the driver's pixel-tuned step
        // into a bounded line delta for the event API.
        let [wheel_y, wheel_x] =
            [delta_y_per_tick, delta_x_per_tick].map(|delta| (delta / 120).clamp(-10, 10));
        let event = CGEvent::new_scroll_event(
            source.clone(),
            ScrollEventUnit::LINE,
            2,
            wheel_y,
            wheel_x,
            0,
        )
        .map_err(|_| anyhow::anyhow!("CGEvent::new_scroll_event failed"))?;
        // Anchor the event at the target screen point so the renderer's wheel
        // hit-test routes the scroll to the element under the cursor.
        unsafe { CGEventSetLocation(event.as_ptr().cast(), x, y) };
        if let Some((wid, location)) = aim.window {
            stamp_window(&event, wid, location);
        }
        // SkyLight reaches backgrounded Chromium/Catalyst; the public path
        // lands on AppKit/WKWebView.
        post_stamped(PostRoute::SkyLightAndPublic, pid, &event, None);
    }
    Ok(())
}

/// Test seam for [`dispatch_mouse_event`]. A test starts a [`Capture`] on its
/// own thread, runs a real input primitive, and reads back the transport each
/// event would have been handed to. Nothing is posted while a capture is
/// active, so the tests need no window server, target app, or TCC grant.
#[cfg(test)]
mod post_sink {
    use super::PostRoute;
    use core_graphics::event::{CGEvent, EventField};
    use std::cell::RefCell;

    pub(super) const MODIFIER_MASK: u64 = 0x0002_0000 // shift
        | 0x0004_0000 // control
        | 0x0008_0000 // option
        | 0x0010_0000; // command

    /// One event handed to a transport: its type name, the transport, and the
    /// button number stamped on it (0 left, 1 right, 2 middle).
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub(super) struct Posted {
        pub event: String,
        pub route: PostRoute,
        pub button: i64,
    }

    impl Posted {
        pub(super) fn new(event: &str, route: PostRoute, button: i64) -> Self {
            Self {
                event: event.to_owned(),
                route,
                button,
            }
        }
    }

    struct State {
        skylight_available: bool,
        posted: Vec<Posted>,
        /// Target pid argument handed to `dispatch_mouse_event`, parallel to `posted`.
        pids: Vec<i32>,
        /// Hardware cursor warps, which a capture also swallows.
        warp_points: Vec<(f64, f64)>,
        /// Optional simulated cursor position (`Some(None)` simulates read failure).
        simulated_cursor: Option<Option<core_graphics::geometry::CGPoint>>,
        /// Modifier flags carried by each posted event, parallel to `posted`.
        modifiers: Vec<u64>,
        window_routing: Vec<[i64; 4]>,
        /// Field 40 (`EVENT_TARGET_UNIX_PROCESS_ID`), parallel to `posted`.
        target_pids: Vec<i64>,
        /// `MOUSE_EVENT_CLICK_STATE`, parallel to `posted`.
        click_states: Vec<i64>,
        /// `(MOUSE_EVENT_DELTA_X, MOUSE_EVENT_DELTA_Y)`, parallel to `posted`.
        deltas: Vec<(i64, i64)>,
        locations: Vec<(f64, f64)>,
        pending_handback: Option<super::PendingHandback>,
    }

    thread_local! {
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    }

    pub(super) struct Capture;

    impl Capture {
        /// Start capturing on this thread, with the SkyLight SPI reported as
        /// present or absent.
        pub(super) fn start(skylight_available: bool) -> Self {
            Self::init(skylight_available, None)
        }

        /// Start capturing on this thread with a simulated hardware cursor
        /// position (`None` simulates a failed location read).
        pub(super) fn with_cursor(skylight_available: bool, cursor: Option<(f64, f64)>) -> Self {
            Self::init(
                skylight_available,
                Some(cursor.map(|(x, y)| core_graphics::geometry::CGPoint::new(x, y))),
            )
        }

        fn init(
            skylight_available: bool,
            simulated_cursor: Option<Option<core_graphics::geometry::CGPoint>>,
        ) -> Self {
            STATE.with(|state| {
                *state.borrow_mut() = Some(State {
                    skylight_available,
                    posted: Vec::new(),
                    pids: Vec::new(),
                    warp_points: Vec::new(),
                    simulated_cursor,
                    modifiers: Vec::new(),
                    window_routing: Vec::new(),
                    target_pids: Vec::new(),
                    click_states: Vec::new(),
                    deltas: Vec::new(),
                    locations: Vec::new(),
                    pending_handback: None,
                });
            });
            Self
        }

        pub(super) fn set_cursor(&self, cursor: Option<(f64, f64)>) {
            STATE.with(|state| {
                if let Some(state) = state.borrow_mut().as_mut() {
                    state.simulated_cursor =
                        Some(cursor.map(|(x, y)| core_graphics::geometry::CGPoint::new(x, y)));
                }
            });
        }

        /// Shift/control/option/command flags of each posted event. The rest of
        /// the flag word reflects whatever keys the developer holds while the
        /// tests run, so it is masked out.
        pub(super) fn modifiers(&self) -> Vec<u64> {
            STATE.with(|state| {
                state
                    .borrow()
                    .as_ref()
                    .map(|state| state.modifiers.clone())
                    .unwrap_or_default()
            })
        }

        pub(super) fn posted(&self) -> Vec<Posted> {
            STATE.with(|state| {
                state
                    .borrow()
                    .as_ref()
                    .map(|state| state.posted.clone())
                    .unwrap_or_default()
            })
        }

        pub(super) fn pids(&self) -> Vec<i32> {
            STATE.with(|state| state.borrow().as_ref().unwrap().pids.clone())
        }

        pub(super) fn window_routing(&self) -> Vec<[i64; 4]> {
            STATE.with(|state| state.borrow().as_ref().unwrap().window_routing.clone())
        }

        pub(super) fn target_pids(&self) -> Vec<i64> {
            STATE.with(|state| state.borrow().as_ref().unwrap().target_pids.clone())
        }

        pub(super) fn click_states(&self) -> Vec<i64> {
            STATE.with(|state| state.borrow().as_ref().unwrap().click_states.clone())
        }

        pub(super) fn deltas(&self) -> Vec<(i64, i64)> {
            STATE.with(|state| state.borrow().as_ref().unwrap().deltas.clone())
        }

        /// Each posted event's screen location.
        pub(super) fn locations(&self) -> Vec<(f64, f64)> {
            STATE.with(|state| state.borrow().as_ref().unwrap().locations.clone())
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            STATE.with(|state| *state.borrow_mut() = None);
        }
    }

    pub(super) fn is_active() -> bool {
        STATE.with(|state| state.borrow().is_some())
    }

    /// The active capture's own handback slot. `f` may warp the cursor, so the
    /// state is not borrowed while it runs.
    pub(super) fn with_pending_handback<T>(
        f: impl FnOnce(&mut Option<super::PendingHandback>) -> T,
    ) -> T {
        let swap = |slot: &mut Option<super::PendingHandback>| {
            STATE.with(|state| {
                let mut state = state.borrow_mut();
                std::mem::swap(&mut state.as_mut().unwrap().pending_handback, slot);
            });
        };
        let mut slot = None;
        swap(&mut slot);
        let result = f(&mut slot);
        swap(&mut slot);
        result
    }

    /// Record a cursor warp when a capture is active; returns whether it did.
    pub(super) fn record_warp(point: core_graphics::geometry::CGPoint) -> bool {
        STATE.with(|state| {
            let mut state = state.borrow_mut();
            let Some(state) = state.as_mut() else {
                return false;
            };
            state.warp_points.push((point.x, point.y));
            if state.simulated_cursor.is_some() {
                state.simulated_cursor = Some(Some(point));
            }
            true
        })
    }

    pub(super) fn cursor_override() -> Option<Option<core_graphics::geometry::CGPoint>> {
        STATE.with(|state| state.borrow().as_ref().and_then(|s| s.simulated_cursor))
    }

    impl Capture {
        pub(super) fn warps(&self) -> usize {
            STATE.with(|state| {
                state
                    .borrow()
                    .as_ref()
                    .map_or(0, |state| state.warp_points.len())
            })
        }

        pub(super) fn warp_points(&self) -> Vec<(f64, f64)> {
            STATE.with(|state| {
                state
                    .borrow()
                    .as_ref()
                    .map(|state| state.warp_points.clone())
                    .unwrap_or_default()
            })
        }
    }

    pub(super) fn skylight_override() -> Option<bool> {
        STATE.with(|state| {
            state
                .borrow()
                .as_ref()
                .map(|state| state.skylight_available)
        })
    }

    /// Record `event` when a capture is active; returns whether it did.
    pub(super) fn record(route: PostRoute, pid: i32, event: &CGEvent) -> bool {
        STATE.with(|state| {
            let mut state = state.borrow_mut();
            let Some(state) = state.as_mut() else {
                return false;
            };
            state.posted.push(Posted {
                event: format!("{:?}", event.get_type()),
                route,
                button: event.get_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER),
            });
            state.pids.push(pid);
            state
                .modifiers
                .push(event.get_flags().bits() & MODIFIER_MASK);
            state
                .window_routing
                .push([51, 91, 92, 58].map(|field| event.get_integer_value_field(field)));
            state.target_pids.push(event.get_integer_value_field(40));
            state
                .click_states
                .push(event.get_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE));
            state.deltas.push((
                event.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_X),
                event.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y),
            ));
            let location = event.location();
            state.locations.push((location.x, location.y));
            true
        })
    }
}

#[cfg(test)]
mod tests {
    use super::post_sink::{Capture, Posted};
    use super::*;

    const AT: (f64, f64) = (100.0, 100.0);

    fn in_window() -> Aim {
        Aim::in_window(7, AT, (10.0, 10.0))
    }

    fn click(aim: Aim, button: PointerButton, delivery: PidClick) {
        assert!(click_pid(1, aim, button, 1, delivery, &|| true).unwrap());
    }

    fn drag(from: Aim, to: Aim) -> Drag<'static> {
        Drag {
            from,
            to,
            duration_ms: 0,
            steps: 1,
            modifiers: &[],
            button: PointerButton::Left,
        }
    }

    fn window_drag(from: (f64, f64), to: (f64, f64), steps: usize) -> Drag<'static> {
        Drag {
            steps,
            ..drag(Aim::in_window(7, from, from), Aim::in_window(7, to, to))
        }
    }

    /// Measures Quartz event construction and pacing with the native sink
    /// intercepted. No cursor warp, event injection or application is needed.
    #[tokio::test]
    #[ignore = "local dispatch microbenchmark"]
    async fn desktop_click_dispatch_timing() {
        use cua_driver_core::desktop_state::DesktopMode;
        for mode in [DesktopMode::Background, DesktopMode::Foreground] {
            mode.scope(async {
                let mut samples = Vec::new();
                for i in 0..105 {
                    let capture = Capture::start(false);
                    let position =
                        CGEvent::new(super::super::source::agent_event_source().unwrap())
                            .unwrap()
                            .location();
                    let start = std::time::Instant::now();
                    click_desktop(
                        PromptInput::Allow,
                        (position.x, position.y),
                        PointerButton::Left,
                        1,
                        &[],
                        CursorReturn::Leave,
                        &|| Ok(()),
                    )
                    .unwrap();
                    let elapsed = start.elapsed();
                    assert_eq!(capture.warps(), 1);
                    assert_eq!(capture.posted().len(), 3);
                    if i >= 5 {
                        samples.push(elapsed);
                    }
                }
                samples.sort_unstable();
                eprintln!(
                    "{mode:?} Quartz click with captured posts, n=100 p50={:?} p95={:?} p99={:?}",
                    samples[49], samples[94], samples[98]
                );
            })
            .await;
        }
    }

    #[test]
    fn a_revoked_drag_releases_at_the_last_admitted_point() {
        use PointerKind::*;
        let mut sent = Vec::new();
        let mut calls = 0;
        let result = play_drag(
            foreground_drag_events((1., 1.), (9., 9.), 4),
            || {
                calls += 1;
                anyhow::ensure!(calls < 4, "focus moved");
                Ok(())
            },
            |event| {
                sent.push((event.kind, event.point.0));
                Ok(())
            },
            |_| {},
        );
        assert!(result.is_err());
        assert_eq!(sent, [(Move, 1.), (Down, 1.), (Dragged, 3.), (Up, 3.)]);
    }

    #[test]
    fn background_middle_click_preserves_exact_window_routing() {
        let capture = Capture::start(true);
        click(in_window(), PointerButton::Middle, PidClick::Background);
        let routing = capture.window_routing();
        assert_eq!(routing.len(), 3);
        for fields in &routing {
            assert_eq!(&fields[..3], &[7, 7, 7]);
            assert_ne!(fields[3], 0, "window stamps require a click-group ID");
        }
        assert_eq!(routing[0][3], routing[1][3]);
        assert_eq!(routing[1][3], routing[2][3]);
        assert_eq!(
            capture.posted(),
            [
                Posted::new("MouseMoved", PostRoute::SkyLight, 0),
                Posted::new("OtherMouseDown", PostRoute::SkyLight, 2),
                Posted::new("OtherMouseUp", PostRoute::SkyLight, 2),
            ]
        );
    }

    #[test]
    fn background_middle_click_uses_public_fallback_once() {
        let capture = Capture::start(false);
        click(in_window(), PointerButton::Middle, PidClick::Background);
        assert_eq!(
            capture.posted(),
            [
                Posted::new("MouseMoved", PostRoute::PublicPid, 0),
                Posted::new("OtherMouseDown", PostRoute::PublicPid, 2),
                Posted::new("OtherMouseUp", PostRoute::PublicPid, 2),
            ]
        );
    }

    #[test]
    fn window_less_middle_click_keeps_window_routing_unset() {
        let capture = Capture::start(true);
        click(
            Aim::desktop(100.0, 100.0),
            PointerButton::Middle,
            PidClick::Background,
        );
        assert_eq!(capture.window_routing(), [[0; 4]; 3]);
        assert_eq!(
            capture.posted(),
            [
                Posted::new("MouseMoved", PostRoute::SkyLight, 0),
                Posted::new("OtherMouseDown", PostRoute::SkyLight, 2),
                Posted::new("OtherMouseUp", PostRoute::SkyLight, 2),
            ]
        );
    }

    /// `still_target` runs once, after both primers and before any button
    /// event at the target point.
    #[test]
    fn background_route_rechecks_the_target_once_before_its_first_down() {
        for count in [1, 2] {
            let plan = click_plan((564.0, 504.0), (394.0, 310.0), count, ClickRecipe::CHROMIUM);
            assert_eq!(first_target_down(&plan), Some(3), "count {count}");
            assert!(plan[..3].iter().all(PointerStep::is_primer));
        }
        let capture = Capture::start(true);
        let mut asked = std::cell::Cell::new(0);
        let clicked = click_pid(
            1,
            in_window(),
            PointerButton::Left,
            2,
            PidClick::Background,
            &|| {
                asked.set(asked.get() + 1);
                false
            },
        );
        assert!(!clicked.unwrap());
        assert_eq!(*asked.get_mut(), 1);
        assert_eq!(capture.locations(), [AT, OFF_SCREEN, OFF_SCREEN]);
    }

    #[test]
    fn background_route_stamps_the_window_local_point_a_real_click_carries() {
        let frame = crate::tools::px_frame::WindowPxFrame {
            bounds: crate::windows::WindowBounds {
                x: 170.0,
                y: 194.0,
                width: 760.0,
                height: 460.0,
            },
            scale: 2.0,
            native_size: (1520, 920),
        };
        let capture_local = (394.0, 310.0);
        let admitted_native = (capture_local.0 * frame.scale, capture_local.1 * frame.scale);
        let (screen, local) = frame.to_screen(admitted_native.0, admitted_native.1);
        assert_eq!((screen, local), ((564.0, 504.0), capture_local));

        use PointerKind::*;
        let plan = click_plan(screen, local, 1, ClickRecipe::CHROMIUM);
        assert_eq!(
            plan,
            [
                (Move, screen, local, 0, 2, 15),
                (Down, OFF_SCREEN, (-10_000.0, -10_000.0), 1, 1, 1),
                (Up, OFF_SCREEN, (-10_000.0, -10_000.0), 1, 2, 100),
                (Down, screen, local, 1, 3, 1),
                (Up, screen, local, 1, 3, 0),
            ]
            .map(|(kind, point, local, click_state, phase, delay_after_ms)| {
                PointerStep {
                    kind,
                    point,
                    local,
                    click_state,
                    phase,
                    subtype: 3,
                    delay_after_ms,
                }
            })
        );
    }

    #[test]
    fn foreground_drag_plan_is_one_coherent_gesture() {
        let events = foreground_drag_events((10.0, 20.0), (40.0, 80.0), 3);
        let kinds: Vec<_> = events.iter().map(|event| event.kind).collect();
        assert_eq!(
            kinds,
            [
                PointerKind::Move,
                PointerKind::Down,
                PointerKind::Dragged,
                PointerKind::Dragged,
                PointerKind::Dragged,
                PointerKind::Up,
            ]
        );
        let points: Vec<_> = events.iter().map(|event| event.point).collect();
        assert_eq!(
            points,
            [
                (10.0, 20.0),
                (10.0, 20.0),
                (20.0, 40.0),
                (30.0, 60.0),
                (40.0, 80.0),
                (40.0, 80.0),
            ]
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.kind == PointerKind::Up)
                .count(),
            1,
            "the HID gesture must release exactly once"
        );
        let cursor_plan: Vec<_> = events
            .iter()
            .filter(|event| matches!(event.kind, PointerKind::Move | PointerKind::Dragged))
            .map(|event| event.point)
            .collect();
        assert_eq!(
            cursor_plan,
            [(10.0, 20.0), (20.0, 40.0), (30.0, 60.0), (40.0, 80.0)]
        );
    }

    #[test]
    fn foreground_drag_plan_keeps_a_drag_sample_for_zero_steps() {
        let events = foreground_drag_events((1.0, 2.0), (3.0, 4.0), 0);
        assert_eq!(events.len(), 4);
        assert_eq!(events[2].kind, PointerKind::Dragged);
        assert_eq!(events[2].point, (3.0, 4.0));
        assert_eq!(events[2].delta, (2, 2));
        assert_eq!(events[3].delta, (0, 0));
    }

    #[test]
    fn foreground_drag_posts_unstamped_hid_events_with_deltas_and_no_cursor_warps() {
        for (pid, path) in [
            (4242, window_drag((10.0, 20.0), (40.0, 80.0), 3)),
            (
                0,
                Drag {
                    steps: 3,
                    ..drag(Aim::desktop(10.0, 20.0), Aim::desktop(40.0, 80.0))
                },
            ),
        ] {
            let capture = Capture::start(true);
            let mut observed = Vec::new();
            drag_foreground(PromptInput::Allow, pid, path, |x, y| observed.push((x, y))).unwrap();

            assert_eq!(
                capture.warps(),
                0,
                "drag_foreground must not warp the cursor"
            );
            assert_eq!(
                capture.posted(),
                [
                    Posted::new("MouseMoved", PostRoute::Hid, 0),
                    Posted::new("LeftMouseDown", PostRoute::Hid, 0),
                    Posted::new("LeftMouseDragged", PostRoute::Hid, 0),
                    Posted::new("LeftMouseDragged", PostRoute::Hid, 0),
                    Posted::new("LeftMouseDragged", PostRoute::Hid, 0),
                    Posted::new("LeftMouseUp", PostRoute::Hid, 0),
                ]
            );
            assert_eq!(capture.pids(), [0; 6], "HID drag must dispatch with pid 0");
            assert_eq!(
                capture.window_routing(),
                [[0; 4]; 6],
                "HID drag events must not carry window-routing stamps"
            );
            assert_eq!(
                capture.target_pids(),
                [0; 6],
                "HID drag events must not carry a target pid stamp"
            );
            assert_eq!(capture.click_states(), [0, 1, 1, 1, 1, 1]);
            assert_eq!(
                capture.deltas(),
                [(0, 0), (0, 0), (10, 20), (10, 20), (10, 20), (0, 0)]
            );
            assert_eq!(
                capture.locations(),
                [
                    (10.0, 20.0),
                    (10.0, 20.0),
                    (20.0, 40.0),
                    (30.0, 60.0),
                    (40.0, 80.0),
                    (40.0, 80.0),
                ]
            );
            assert_eq!(
                observed,
                [(10.0, 20.0), (20.0, 40.0), (30.0, 60.0), (40.0, 80.0)]
            );
        }
    }

    #[test]
    fn foreground_drag_deltas_accumulate_without_rounding_drift() {
        let events = foreground_drag_events((0.0, 0.0), (10.0, -5.0), 3);
        let deltas: Vec<_> = events
            .iter()
            .filter(|event| event.kind == PointerKind::Dragged)
            .map(|event| event.delta)
            .collect();
        assert_eq!(deltas, [(3, -2), (4, -1), (3, -2)]);
        assert_eq!(deltas.iter().map(|d| d.0).sum::<i64>(), 10);
        assert_eq!(deltas.iter().map(|d| d.1).sum::<i64>(), -5);

        // An aborted drag's synthetic Up releases with a zero delta.
        let mut sent_deltas = Vec::new();
        let mut calls = 0;
        let _ = play_drag(
            events,
            || {
                calls += 1;
                anyhow::ensure!(calls < 4, "revoked");
                Ok(())
            },
            |event| {
                sent_deltas.push((event.kind, event.delta));
                Ok(())
            },
            |_| {},
        );
        assert_eq!(sent_deltas.last(), Some(&(PointerKind::Up, (0, 0))));
    }

    #[test]
    fn foreground_drag_deltas_saturate_on_extreme_coordinates() {
        let single = foreground_drag_events((-1e20, -1e20), (1e20, 1e20), 1);
        assert_eq!(single.len(), 4);
        assert_eq!(single[0].delta, (0, 0));
        assert_eq!(single[1].delta, (0, 0));
        assert_eq!(single[2].kind, PointerKind::Dragged);
        assert_eq!(single[2].delta, (i64::MAX, i64::MAX));
        assert_eq!(single[3].delta, (0, 0));

        let multi = foreground_drag_events((-1e20, -1e20), (1e20, 1e20), 3);
        let deltas: Vec<_> = multi
            .iter()
            .filter(|event| event.kind == PointerKind::Dragged)
            .map(|event| event.delta)
            .collect();
        assert_eq!(deltas, [(0, 0), (i64::MAX, i64::MAX), (0, 0)]);

        let reverse = foreground_drag_events((1e20, 1e20), (-1e20, -1e20), 1);
        assert_eq!(reverse[2].delta, (i64::MIN, i64::MIN));
    }

    #[test]
    fn global_drag_events_use_hardware_like_source_and_button_fields() {
        use core_graphics::event::EventField;
        use core_graphics::event_source::CGEventSourceStateID;

        let point = CGPoint::new(10.0, 20.0);
        let cases = [
            (CGEventType::LeftMouseDown, 1, 1.0),
            (CGEventType::LeftMouseDragged, 1, 1.0),
            (CGEventType::LeftMouseUp, 0, 0.0),
        ];
        for (event_type, click_state, pressure) in cases {
            let event = global_mouse_event(event_type, point, CGMouseButton::Left).unwrap();
            assert_eq!(
                event.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA),
                crate::input::source::AGENT_EVENT_SOURCE_USER_DATA
            );
            assert_eq!(
                event.get_integer_value_field(EventField::EVENT_SOURCE_STATE_ID),
                CGEventSourceStateID::CombinedSessionState as i64
            );
            assert_eq!(
                event.get_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE),
                click_state
            );
            assert_eq!(
                event.get_double_value_field(EventField::MOUSE_EVENT_PRESSURE),
                pressure
            );
        }
    }

    #[test]
    fn skylight_preferred_posts_once_and_never_through_both_transports() {
        for (available, route) in [(true, PostRoute::SkyLight), (false, PostRoute::PublicPid)] {
            let _capture = Capture::start(available);
            assert_eq!(
                background_route(),
                route,
                "the public API is only a fallback for a missing SPI"
            );
        }
    }

    /// The left background click has posted each event once since the
    /// duplicate-delivery fix. This pins that sequence so the other pointer
    /// primitives can be held to the same shape.
    #[test]
    fn background_left_click_posts_one_move_and_one_down_up_pair_through_skylight() {
        let capture = Capture::start(true);
        click(in_window(), PointerButton::Left, PidClick::Background);
        assert_eq!(
            capture.posted(),
            [
                Posted::new("MouseMoved", PostRoute::SkyLight, 0),
                // Off-screen primer pair that satisfies Chromium's activation gate.
                Posted::new("LeftMouseDown", PostRoute::SkyLight, 0),
                Posted::new("LeftMouseUp", PostRoute::SkyLight, 0),
                Posted::new("LeftMouseDown", PostRoute::SkyLight, 0),
                Posted::new("LeftMouseUp", PostRoute::SkyLight, 0),
            ]
        );
        assert_eq!(capture.locations(), [AT, OFF_SCREEN, OFF_SCREEN, AT, AT]);
    }

    #[test]
    fn background_left_click_falls_back_to_the_public_api_once_without_the_spi() {
        let capture = Capture::start(false);
        click(in_window(), PointerButton::Left, PidClick::Background);
        let posted = capture.posted();
        assert_eq!(posted.len(), 5);
        assert!(posted.iter().all(|p| p.route == PostRoute::PublicPid));
    }

    #[test]
    fn native_mouse_route_skips_offscreen_primer_and_uses_normal_mouse_hold() {
        let recipe = ClickRecipe {
            settle_ms: 12,
            hold_ms: 28,
            gap_ms: 80,
            ..ClickRecipe::mouse(true, 0)
        };
        let plan = click_plan((564.0, 504.0), (394.0, 310.0), 2, recipe);
        assert_eq!(
            plan.len(),
            5,
            "move + two down/up pairs without (-1,-1) primer"
        );
        assert!(plan
            .iter()
            .all(|step| (step.point, step.local) == ((564.0, 504.0), (394.0, 310.0))));
        assert!(plan.iter().all(|step| step.subtype == 0));
        assert_eq!(plan[0].kind, PointerKind::Move);
        assert_eq!(plan[0].delay_after_ms, 12);
        assert_eq!(plan[1].kind, PointerKind::Down);
        assert_eq!(plan[1].click_state, 1);
        assert_eq!(plan[1].delay_after_ms, 28);
        assert_eq!(plan[2].kind, PointerKind::Up);
        assert_eq!(plan[2].delay_after_ms, 80);
        assert_eq!(plan[3].kind, PointerKind::Down);
        assert_eq!(plan[3].click_state, 2);
        assert_eq!(plan[3].delay_after_ms, 28);
        assert_eq!(plan[4].kind, PointerKind::Up);
        assert_eq!(plan[4].delay_after_ms, 0);
    }

    #[test]
    fn native_mouse_background_click_posts_once_with_window_routing() {
        let capture = Capture::start(true);
        click(in_window(), PointerButton::Left, PidClick::JavaAwt);
        assert_eq!(
            capture.posted(),
            [
                Posted::new("MouseMoved", PostRoute::SkyLight, 0),
                Posted::new("LeftMouseDown", PostRoute::SkyLight, 0),
                Posted::new("LeftMouseUp", PostRoute::SkyLight, 0),
            ]
        );
        assert_eq!(capture.locations(), [(100.0, 100.0); 3]);
        assert!(capture.window_routing().iter().all(|r| r[..3] == [7, 7, 7]));
        assert_eq!(capture.modifiers(), [0; 3]);

        drop(capture);
        let fallback = Capture::start(false);
        click(in_window(), PointerButton::Left, PidClick::JavaAwt);
        assert!(fallback
            .posted()
            .iter()
            .all(|p| p.route == PostRoute::PublicPid));
    }

    #[test]
    fn background_right_click_posts_one_move_and_one_down_up_pair_through_skylight() {
        let capture = Capture::start(true);
        click(in_window(), PointerButton::Right, PidClick::Background);
        assert_eq!(
            capture.posted(),
            [
                Posted::new("MouseMoved", PostRoute::SkyLight, 0),
                Posted::new("RightMouseDown", PostRoute::SkyLight, 1),
                Posted::new("RightMouseUp", PostRoute::SkyLight, 1),
            ]
        );
    }

    #[test]
    fn background_right_click_falls_back_to_the_public_api_once_without_the_spi() {
        let capture = Capture::start(false);
        click(in_window(), PointerButton::Right, PidClick::Background);
        assert_eq!(
            capture.posted(),
            [
                Posted::new("MouseMoved", PostRoute::PublicPid, 0),
                Posted::new("RightMouseDown", PostRoute::PublicPid, 1),
                Posted::new("RightMouseUp", PostRoute::PublicPid, 1),
            ]
        );
    }

    #[test]
    fn desktop_pointer_move_posts_one_hid_mouse_moved_at_the_target() {
        // Only the post half: the warp half would move the host's pointer.
        let capture = Capture::start(true);
        post_pointer_moved(CGPoint::new(163.0, 159.0)).unwrap();
        assert_eq!(
            capture.posted(),
            [Posted::new("MouseMoved", PostRoute::Hid, 0)]
        );
    }

    #[test]
    fn window_less_right_click_posts_one_down_up_pair() {
        let capture = Capture::start(true);
        click(
            Aim::desktop(100.0, 100.0),
            PointerButton::Right,
            PidClick::Background,
        );
        let events: Vec<_> = capture
            .posted()
            .into_iter()
            .map(|p| (p.event, p.route))
            .collect();
        assert_eq!(
            events,
            [
                ("MouseMoved".to_owned(), PostRoute::SkyLight),
                ("RightMouseDown".to_owned(), PostRoute::SkyLight),
                ("RightMouseUp".to_owned(), PostRoute::SkyLight),
            ]
        );
    }

    #[test]
    fn background_drag_plan_is_one_gesture_from_start_to_drop() {
        use PointerKind::*;
        let plan = background_drag_plan((100.0, 200.0), (300.0, 100.0), 4, 400, None);
        let kinds: Vec<_> = plan.iter().map(|step| step.kind).collect();
        assert_eq!(
            kinds,
            [Move, Down, Up, Down, Dragged, Dragged, Dragged, Dragged, Up]
        );
        assert_eq!(plan[0].point, (100.0, 200.0));
        assert_eq!(
            plan[1].point,
            (-1.0, -1.0),
            "the primer click stays off-screen"
        );
        assert_eq!(plan[3].point, (100.0, 200.0));
        assert_eq!(plan[4].point, (150.0, 175.0));
        assert_eq!(
            plan[7].point,
            (300.0, 100.0),
            "the last drag lands on the drop point"
        );
        assert_eq!(plan[8].point, (300.0, 100.0));
        for step in &plan[3..] {
            assert_eq!(step.phase, 3, "down, drags and up share one gesture phase");
            assert_eq!(step.click_state, 1);
        }
        assert_eq!(plan[4].delay_after_ms, 100);
        assert!(
            plan[7].delay_after_ms >= 50,
            "the drop point settles before release"
        );
    }

    #[test]
    fn macos_27_background_drag_stamps_window_local_points() {
        // A window at (170, 194): on macOS 27 a screen-point stamp at
        // (270, 294) would land at (270, 294) inside the window, not (100, 100).
        let origin = (170.0, 194.0);
        let plan = |origin| background_drag_plan((270.0, 294.0), (370.0, 394.0), 2, 0, origin);
        let stamps: Vec<_> = plan(Some(origin))
            .iter()
            .map(|step| (step.kind, step.local))
            .collect();
        use PointerKind::*;
        assert_eq!(
            stamps,
            [
                (Move, (100.0, 100.0)),
                (Down, (-10_000.0, -10_000.0)),
                (Up, (-10_000.0, -10_000.0)),
                (Down, (100.0, 100.0)),
                (Dragged, (150.0, 150.0)),
                (Dragged, (200.0, 200.0)),
                (Up, (200.0, 200.0)),
            ]
        );
        assert!(
            plan(None).iter().all(|step| step.local == step.point),
            "before macOS 27 the stamp stays the screen point"
        );
        let at_zero = plan(Some((0.0, 0.0)));
        assert_eq!(
            [at_zero[1].local, at_zero[2].local],
            [(-10_000.0, -10_000.0); 2],
            "a macOS 27+ window at (0, 0) still gets the window-local primer stamp"
        );
    }

    #[test]
    fn background_drag_plan_keeps_one_drag_for_zero_steps() {
        let plan = background_drag_plan((0.0, 0.0), (10.0, 0.0), 0, 0, None);
        let drags: Vec<_> = plan
            .iter()
            .filter(|step| step.kind == PointerKind::Dragged)
            .collect();
        assert_eq!(drags.len(), 1);
        assert_eq!(drags[0].point, (10.0, 0.0));
    }

    #[test]
    fn background_drag_posts_each_event_once_to_the_pid_with_window_routing() {
        let capture = Capture::start(true);
        let mut observed = Vec::new();
        drag_background(
            42,
            Drag {
                modifiers: &["shift"],
                ..window_drag((100.0, 100.0), (200.0, 100.0), 2)
            },
            |x, y| observed.push((x, y)),
            || false,
        )
        .unwrap();
        let posted = capture.posted();
        let events: Vec<_> = posted.iter().map(|posted| posted.event.as_str()).collect();
        assert_eq!(
            events,
            [
                "MouseMoved",
                "LeftMouseDown",
                "LeftMouseUp",
                "LeftMouseDown",
                "LeftMouseDragged",
                "LeftMouseDragged",
                "LeftMouseUp"
            ]
        );
        assert!(
            posted
                .iter()
                .all(|posted| posted.route == PostRoute::SkyLight),
            "a background drag never reaches the HID tap or a second transport"
        );
        let routing = capture.window_routing();
        let gesture = routing[0][3];
        for fields in routing {
            assert_eq!(
                &fields[..3],
                &[7, 7, 7],
                "every event names the exact window"
            );
            assert_eq!(fields[3], gesture, "every event carries one gesture ID");
        }
        assert!(capture
            .modifiers()
            .iter()
            .all(|flags| *flags == 0x0002_0000));
        assert_eq!(observed, [(100.0, 100.0), (150.0, 100.0), (200.0, 100.0)]);
    }

    #[test]
    fn background_right_drag_uses_right_button_events_and_public_fallback() {
        let capture = Capture::start(false);
        drag_background(
            42,
            Drag {
                button: PointerButton::Right,
                ..window_drag((0.0, 0.0), (10.0, 10.0), 1)
            },
            |_, _| {},
            || false,
        )
        .unwrap();
        let posted = capture.posted();
        assert!(posted
            .iter()
            .all(|posted| posted.route == PostRoute::PublicPid));
        let gesture: Vec<_> = posted[3..]
            .iter()
            .map(|posted| (posted.event.as_str(), posted.button))
            .collect();
        assert_eq!(
            gesture,
            [
                ("RightMouseDown", 1),
                ("RightMouseDragged", 1),
                ("RightMouseUp", 1)
            ]
        );
    }

    /// A drag-and-drop session that shows after the second step: the path is
    /// cut there, the drag moves straight to the drop point and repeats there
    /// until the session ends, and the release goes out at the drop point.
    #[test]
    fn background_drag_session_holds_the_drop_point_until_it_ends() {
        let capture = Capture::start(true);
        let mut checks = 0;
        let outcome = drag_background(
            42,
            window_drag((0.0, 0.0), (100.0, 0.0), 4),
            |_, _| {},
            || {
                checks += 1;
                // Not open after step 1; open after step 2 and for two
                // holds at the drop point; closed after the third.
                (2..=4).contains(&checks)
            },
        )
        .unwrap();
        assert_eq!(outcome, BackgroundDragOutcome::DragSession { ended: true });
        let gesture: Vec<_> = capture.posted()[3..]
            .iter()
            .map(|posted| posted.event.clone())
            .zip(capture.locations()[3..].iter().copied())
            .collect();
        let at = |event: &str, x: f64| (event.to_owned(), (x, 0.0));
        assert_eq!(
            gesture,
            [
                at("LeftMouseDown", 0.0),
                at("LeftMouseDragged", 25.0),
                at("LeftMouseDragged", 50.0),
                at("LeftMouseDragged", 100.0),
                at("LeftMouseDragged", 100.0),
                at("LeftMouseDragged", 100.0),
                at("LeftMouseUp", 100.0),
            ],
            "the rest of the path is skipped and every later event is at the drop point"
        );
    }

    #[test]
    fn background_drag_session_that_never_ends_reports_it() {
        let capture = Capture::start(true);
        let outcome = drag_background(
            42,
            window_drag((0.0, 0.0), (100.0, 0.0), 2),
            |_, _| {},
            || true,
        )
        .unwrap();
        assert_eq!(outcome, BackgroundDragOutcome::DragSession { ended: false });
        assert_eq!(capture.posted().last().unwrap().event, "LeftMouseUp");
        assert_eq!(capture.locations().last(), Some(&(100.0, 0.0)));
    }

    /// Every global-HID pointer primitive checks for a security prompt before
    /// its first warp or event. Removing one of those checks fails here.
    #[test]
    fn hid_pointer_primitives_send_nothing_onto_a_security_prompt() {
        use crate::security_prompt::{fixture::PromptShown, PromptProtected};
        type Primitive = fn(PromptInput) -> anyhow::Result<()>;
        let primitives: [(&str, Primitive); 5] = [
            ("click_desktop", |prompt| {
                let (right, leave) = (PointerButton::Right, CursorReturn::Leave);
                click_desktop(prompt, (5.0, 5.0), right, 1, &[], leave, &|| Ok(()))
            }),
            ("click_desktop (restoring the cursor)", |prompt| {
                let (middle, inline) = (PointerButton::Middle, CursorReturn::Inline);
                click_desktop(prompt, (5.0, 5.0), middle, 1, &[], inline, &|| Ok(()))
            }),
            ("scroll_wheel_desktop", |prompt| {
                scroll_wheel_desktop(prompt, 5.0, 5.0, -12, 0, 1)
            }),
            ("drag_foreground", |prompt| {
                let path = drag(Aim::desktop(5.0, 5.0), Aim::desktop(6.0, 6.0));
                drag_foreground(prompt, 0, path, |_, _| {})
            }),
            ("drag_foreground (window)", |prompt| {
                drag_foreground(prompt, 1, window_drag((5.0, 5.0), (6.0, 6.0), 1), |_, _| {})
            }),
        ];
        let _prompt = PromptShown::start();
        for (name, primitive) in primitives {
            let capture = Capture::start(true);
            let error = primitive(PromptInput::Refuse).expect_err(name);
            assert_eq!(
                error
                    .downcast_ref::<PromptProtected>()
                    .map(|p| p.owner.as_str()),
                Some("SecurityAgent"),
                "{name}: {error}"
            );
            assert!(capture.posted().is_empty(), "{name} posted onto the prompt");
            assert_eq!(capture.warps(), 0, "{name} moved the cursor");
            drop(capture);

            // Unrestricted mode lifts the refusal: the same call goes out.
            let capture = Capture::start(true);
            primitive(PromptInput::Allow).unwrap_or_else(|error| panic!("{name}: {error}"));
            assert!(
                !capture.posted().is_empty(),
                "{name} sent nothing when allowed"
            );
            assert!(
                capture.posted().iter().all(|p| p.route == PostRoute::Hid),
                "{name} left the HID queue"
            );
        }
    }

    /// A HID drag presses at its start and releases at its end: either one
    /// on a prompt answers it, so each endpoint is checked on its own.
    #[test]
    fn a_hid_drag_is_refused_when_either_end_is_on_a_prompt() {
        use crate::security_prompt::{fixture::PromptShown, PromptProtected};
        // The prompt covers (100..200, 100..200); the other end is off it.
        let _prompt = PromptShown::over((100.0, 100.0, 100.0, 100.0));
        for (from, to) in [
            ((150.0, 150.0), (10.0, 10.0)),
            ((10.0, 10.0), (150.0, 150.0)),
        ] {
            for path in [
                drag(Aim::desktop(from.0, from.1), Aim::desktop(to.0, to.1)),
                window_drag(from, to, 1),
            ] {
                let capture = Capture::start(true);
                let result = drag_foreground(PromptInput::Refuse, 1, path, |_, _| {});
                let error = result.expect_err("a drag onto or off a prompt is refused");
                assert!(error.is::<PromptProtected>(), "{error}");
                assert!(capture.posted().is_empty(), "{from:?}->{to:?} posted");
                assert_eq!(capture.warps(), 0);
            }
        }
        // Clear of the prompt at both ends, the drag goes out.
        let capture = Capture::start(true);
        drag_foreground(
            PromptInput::Refuse,
            0,
            drag(Aim::desktop(10.0, 10.0), Aim::desktop(20.0, 20.0)),
            |_, _| {},
        )
        .unwrap();
        assert!(!capture.posted().is_empty());
    }

    #[test]
    fn window_less_background_drag_is_refused_before_posting() {
        let capture = Capture::start(true);
        let error = drag_background(
            42,
            drag(Aim::desktop(0.0, 0.0), Aim::desktop(10.0, 10.0)),
            |_, _| {},
            || false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("window_id"));
        assert!(capture.posted().is_empty());
    }

    #[test]
    fn a_warp_has_landed_once_the_cursor_reads_within_half_a_point_of_the_target() {
        let target = CGPoint::new(100.25, 200.75);
        assert!(cursor_at(target, target));
        assert!(cursor_at(CGPoint::new(100.5, 200.5), target));
        assert!(cursor_at(CGPoint::new(99.75, 201.25), target));
        assert!(!cursor_at(CGPoint::new(101.0, 200.75), target));
        assert!(!cursor_at(CGPoint::new(100.25, 199.0), target));
        assert!(!cursor_at(CGPoint::new(0.0, 0.0), target));
    }

    #[test]
    fn cursor_still_at_injected_point_respects_tolerance_and_finiteness() {
        let injected = CGPoint::new(-100.0, 200.0);
        assert!(cursor_still_at_injected_point(injected, injected));
        assert!(cursor_still_at_injected_point(
            CGPoint::new(-98.0, 198.0),
            injected
        ));
        assert!(cursor_still_at_injected_point(
            CGPoint::new(-102.0, 202.0),
            injected
        ));
        assert!(!cursor_still_at_injected_point(
            CGPoint::new(-97.9, 200.0),
            injected
        ));
        assert!(!cursor_still_at_injected_point(
            CGPoint::new(-100.0, 202.1),
            injected
        ));
        assert!(!cursor_still_at_injected_point(
            CGPoint::new(f64::NAN, 200.0),
            injected
        ));
        assert!(!cursor_still_at_injected_point(
            CGPoint::new(-100.0, f64::INFINITY),
            injected
        ));
        assert!(!cursor_still_at_injected_point(
            CGPoint::new(f64::NEG_INFINITY, 200.0),
            injected
        ));
    }

    #[test]
    fn restore_cursor_if_unmoved_skips_when_location_is_unavailable() {
        let capture = Capture::with_cursor(true, None);
        assert!(!restore_cursor_if_unmoved(
            CGPoint::new(10.0, 20.0),
            CGPoint::new(300.0, 400.0)
        ));
        assert_eq!(capture.warps(), 0);
    }

    fn left_click(
        target: (f64, f64),
        cursor_return: CursorReturn,
        before_down: &dyn Fn() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let left = PointerButton::Left;
        click_desktop(
            PromptInput::Allow,
            target,
            left,
            1,
            &[],
            cursor_return,
            before_down,
        )
    }

    const PRIOR: (f64, f64) = (10.0, 20.0);
    const TARGET: (f64, f64) = (300.0, 400.0);

    fn deferred_click(target: (f64, f64)) {
        left_click(target, CursorReturn::Deferred, &|| Ok(())).unwrap();
    }

    fn pending_due() -> Option<Instant> {
        with_pending_handback(|pending| pending.as_ref().map(|last| last.due))
    }

    #[test]
    fn a_deferred_click_returns_before_the_cursor_goes_back() {
        let capture = Capture::with_cursor(true, Some(PRIOR));
        let started = Instant::now();
        deferred_click(TARGET);
        assert_eq!(capture.warp_points(), [TARGET]);
        let due = pending_due().unwrap();
        assert!(due >= started + CURSOR_RESTORE_SETTLE);
        await_cursor_handback();
        assert!(Instant::now() >= due);
        assert_eq!(capture.warp_points(), [TARGET, PRIOR]);
        // The background task then finds nothing left to do.
        finish_handback(due);
        assert_eq!(capture.warps(), 2);
        drop(capture);

        // The user moves the mouse during the wait.
        let capture = Capture::with_cursor(true, Some(PRIOR));
        deferred_click(TARGET);
        capture.set_cursor(Some((500.0, 600.0)));
        await_cursor_handback();
        assert_eq!(capture.warp_points(), [TARGET]);
        drop(capture);

        // Nothing to hand back.
        let _capture = Capture::with_cursor(true, Some(TARGET));
        deferred_click(TARGET);
        assert!(pending_due().is_none());
    }

    #[test]
    fn a_burst_of_clicks_ends_where_the_user_had_the_cursor() {
        let second = (50.0, 60.0);
        let capture = Capture::with_cursor(true, Some(PRIOR));
        deferred_click(TARGET);
        let first_due = pending_due().unwrap();
        deferred_click(second);
        // The first click's task wakes up during the second one's wait.
        finish_handback(first_due);
        assert_eq!(capture.warp_points(), [TARGET, second]);
        await_cursor_handback();
        assert_eq!(capture.warp_points(), [TARGET, second, PRIOR]);
        drop(capture);

        // A cancelled second click hands the cursor back at once.
        let capture = Capture::with_cursor(true, Some(PRIOR));
        deferred_click(TARGET);
        let cancel = || anyhow::bail!("cancelled");
        left_click(second, CursorReturn::Deferred, &cancel).unwrap_err();
        assert_eq!(capture.warp_points(), [TARGET, second, PRIOR]);
        assert!(pending_due().is_none());
        drop(capture);

        // The user moved the mouse between the clicks.
        let moved = (500.0, 600.0);
        let capture = Capture::with_cursor(true, Some(PRIOR));
        deferred_click(TARGET);
        capture.set_cursor(Some(moved));
        deferred_click(second);
        await_cursor_handback();
        assert_eq!(capture.warp_points(), [TARGET, second, moved]);
    }

    #[test]
    fn an_action_that_leaves_the_cursor_cancels_a_pending_handback() {
        let actions: [(&str, fn()); 2] = [
            ("hover", || move_cursor_desktop(TARGET.0, TARGET.1).unwrap()),
            ("click", || {
                left_click(TARGET, CursorReturn::Leave, &|| Ok(())).unwrap()
            }),
        ];
        for (name, action) in actions {
            let capture = Capture::with_cursor(true, Some(PRIOR));
            deferred_click(TARGET);
            let due = pending_due().unwrap();
            action();
            finish_handback(due);
            assert_eq!(capture.warp_points(), [TARGET, TARGET], "{name}");
        }
    }

    #[test]
    fn a_drag_takes_over_a_pending_handback() {
        use crate::security_prompt::fixture::PromptShown;
        let path = || drag(Aim::desktop(5.0, 5.0), Aim::desktop(6.0, 6.0));
        let capture = Capture::with_cursor(true, Some(PRIOR));
        deferred_click(TARGET);
        let dropped = |_| capture.set_cursor(Some((6.0, 6.0)));
        let allow = PromptInput::Allow;
        drag_foreground_restoring_cursor(allow, 0, path(), |_, _| {}, dropped).unwrap();
        assert_eq!(capture.warp_points(), [TARGET, PRIOR]);
        assert!(pending_due().is_none());
        drop(capture);

        // A refused drag never moved the cursor off the click's target.
        let capture = Capture::with_cursor(true, Some(PRIOR));
        deferred_click(TARGET);
        let _prompt = PromptShown::start();
        let refuse = PromptInput::Refuse;
        drag_foreground_restoring_cursor(refuse, 0, path(), |_, _| {}, |_| {}).unwrap_err();
        assert_eq!(capture.warp_points(), [TARGET, PRIOR]);
    }

    #[test]
    fn click_desktop_restores_cursor_only_when_asked_and_unmoved() {
        let prior = (10.0, 20.0);
        let target = (300.0, 400.0);
        let click = |cursor_return, before_down: &dyn Fn() -> anyhow::Result<()>| {
            left_click(target, cursor_return, before_down)
        };

        let capture = Capture::with_cursor(true, Some(prior));
        click(CursorReturn::Inline, &|| Ok(())).unwrap();
        assert_eq!(capture.warp_points(), vec![target, prior]);
        drop(capture);

        let capture = Capture::with_cursor(true, Some(prior));
        click(CursorReturn::Leave, &|| Ok(())).unwrap();
        assert_eq!(capture.warp_points(), vec![target]);
        drop(capture);

        // The user moves the mouse during the click.
        let capture = Capture::with_cursor(true, Some(prior));
        click(CursorReturn::Inline, &|| {
            capture.set_cursor(Some((500.0, 600.0)));
            Ok(())
        })
        .unwrap();
        assert_eq!(capture.warp_points(), vec![target]);
        drop(capture);

        // A click cancelled after the warp still hands the pointer back.
        let capture = Capture::with_cursor(true, Some(prior));
        let err = click(CursorReturn::Inline, &|| anyhow::bail!("cancelled")).unwrap_err();
        assert!(err.to_string().contains("cancelled"));
        assert_eq!(capture.warp_points(), vec![target, prior]);
        drop(capture);

        // The pointer already was at the target.
        let capture = Capture::with_cursor(true, Some(target));
        click(CursorReturn::Inline, &|| Ok(())).unwrap();
        assert_eq!(capture.warp_points(), vec![target]);
    }

    #[tokio::test]
    async fn foreground_drag_restores_cursor_after_the_drop_only_when_isolated_and_unmoved() {
        use cua_driver_core::desktop_state::DesktopMode::{self, Background, Foreground};
        let (prior, from, to) = ((10.0, 20.0), (100.0, 100.0), (300.0, 400.0));
        // Runs one drag; `at_drop` is where the pointer is when the drop ends.
        let drag = |mode: DesktopMode, at_drop| {
            mode.scope(async move {
                let capture = Capture::with_cursor(true, Some(prior));
                let mut told = None;
                let path = window_drag(from, to, 1);
                let allow = PromptInput::Allow;
                drag_foreground_restoring_cursor(
                    allow,
                    1,
                    path,
                    |_, _| {},
                    |restoring| {
                        assert_eq!(capture.warps(), 0, "the pointer left before the drop ended");
                        capture.set_cursor(Some(at_drop));
                        told = Some(restoring);
                    },
                )
                .unwrap();
                (told, capture.warp_points())
            })
        };
        assert_eq!(drag(Background, to).await, (Some(true), vec![prior]));
        assert_eq!(drag(Background, (500.0, 600.0)).await, (Some(true), vec![]));
        assert_eq!(drag(Foreground, to).await, (Some(false), vec![]));
    }

    /// The caller decides: a modified element click restores in `--foreground` host
    /// mode too.
    #[tokio::test]
    async fn click_desktop_restore_does_not_depend_on_host_mode() {
        use cua_driver_core::desktop_state::DesktopMode;
        DesktopMode::Foreground
            .scope(async {
                let capture = Capture::with_cursor(true, Some((10.0, 20.0)));
                let target = (300.0, 400.0);
                left_click(target, CursorReturn::Inline, &|| Ok(())).unwrap();
                assert_eq!(capture.warp_points(), vec![target, (10.0, 20.0)]);
            })
            .await;
    }

    #[tokio::test]
    async fn scroll_wheel_desktop_restores_cursor_only_when_isolated_and_unmoved() {
        use cua_driver_core::desktop_state::DesktopMode;
        let prior = (15.0, 25.0);
        let target = (250.0, 350.0);

        // Background mode, cursor stays at target: restores to prior.
        DesktopMode::Background
            .scope(async {
                let capture = Capture::with_cursor(true, Some(prior));
                scroll_wheel_desktop(PromptInput::Allow, target.0, target.1, -12, 0, 1).unwrap();
                assert_eq!(capture.warp_points(), vec![target]);
                await_cursor_handback();
                assert_eq!(capture.warp_points(), vec![target, prior]);
            })
            .await;

        // Background mode, cursor unavailable: skips restore.
        DesktopMode::Background
            .scope(async {
                let capture = Capture::with_cursor(true, None);
                scroll_wheel_desktop(PromptInput::Allow, target.0, target.1, -12, 0, 1).unwrap();
                assert_eq!(capture.warp_points(), vec![target]);
                assert!(pending_due().is_none());
            })
            .await;

        // Foreground host mode: never restores.
        DesktopMode::Foreground
            .scope(async {
                let capture = Capture::with_cursor(true, Some(prior));
                scroll_wheel_desktop(PromptInput::Allow, target.0, target.1, -12, 0, 1).unwrap();
                assert_eq!(capture.warp_points(), vec![target]);
                assert!(pending_due().is_none());
            })
            .await;

        // Background mode, cursor moved after warp: skips restore.
        DesktopMode::Background
            .scope(async {
                let capture = Capture::with_cursor(true, Some(prior));
                // Calling restore_cursor_if_unmoved directly after a move verifies the
                // shared guard used by scroll_wheel_desktop.
                capture.set_cursor(Some((400.0, 500.0)));
                assert!(!restore_cursor_if_unmoved(
                    CGPoint::new(prior.0, prior.1),
                    CGPoint::new(target.0, target.1)
                ));
                assert_eq!(capture.warps(), 0);
            })
            .await;
    }

    #[test]
    fn prepare_background_pixel_click_always_probes_live_key_focus_when_front_matches() {
        // Matching known frontmost + verified owner skips front_process_matches,
        // but still queries live key_focus_pid.
        let mut key_probes = 0usize;
        assert!(!prepare_background_pixel_click_inner(
            (42, 10),
            Some(Some(42)),
            true,
            || {
                key_probes += 1;
                Some(42)
            },
            || panic!("must skip front_process_matches when owner is verified"),
            || Some(10),
            || panic!("must not activate when already focused"),
        ));
        assert_eq!(key_probes, 1);

        // Even when known_front == Some(Some(pid)) and DesktopState is connected
        // and clean, a disagreeing (or missing) live key_focus_pid must trigger
        // activate() (e.g. a non-activating panel holds key focus).
        for (known_front, live_key_focus) in [
            (Some(Some(42)), Some(777)),
            (Some(Some(42)), None),
            (None, Some(777)),
        ] {
            let mut key_probes = 0usize;
            let mut front_probes = 0usize;
            let mut act_calls = 0usize;
            assert!(prepare_background_pixel_click_inner(
                (42, 10),
                known_front,
                true,
                || {
                    key_probes += 1;
                    live_key_focus
                },
                || {
                    front_probes += 1;
                    Some(true)
                },
                || Some(10),
                || {
                    act_calls += 1;
                    true
                },
            ));
            assert_eq!(key_probes, 1);
            assert_eq!(front_probes, 0);
            assert_eq!(act_calls, 1);
        }

        // Still activates when another window of pid is AX-focused.
        let mut key_probes = 0usize;
        let mut activated = 0usize;
        assert!(prepare_background_pixel_click_inner(
            (42, 10),
            Some(Some(42)),
            true,
            || {
                key_probes += 1;
                Some(42)
            },
            || panic!("must skip front_process_matches when owner is verified"),
            || Some(11),
            || {
                activated += 1;
                true
            },
        ));
        assert_eq!(key_probes, 1);
        assert_eq!(activated, 1);

        // Unverified owner or unknown front still probes front_process_matches.
        for (known_front, verified) in [(Some(Some(42)), false), (None, true)] {
            let mut key_probes = 0usize;
            let mut front_probes = 0usize;
            assert!(!prepare_background_pixel_click_inner(
                (42, 10),
                known_front,
                verified,
                || {
                    key_probes += 1;
                    Some(42)
                },
                || {
                    front_probes += 1;
                    Some(true)
                },
                || Some(10),
                || panic!("must not activate when all checks match"),
            ));
            assert_eq!(key_probes, 1);
            assert_eq!(front_probes, 1);
        }

        // Known different (or absent) frontmost pid skips key_focus_pid and activates directly.
        for other_front in [Some(Some(99)), Some(None)] {
            let mut other_activates = 0usize;
            assert!(prepare_background_pixel_click_inner(
                (42, 10),
                other_front,
                true,
                || panic!("must skip key_focus_pid when another pid is frontmost"),
                || panic!("must skip front_process_matches when another pid is frontmost"),
                || panic!("must skip focused_window_id when another pid is frontmost"),
                || {
                    other_activates += 1;
                    true
                },
            ));
            assert_eq!(other_activates, 1);
        }
    }
}

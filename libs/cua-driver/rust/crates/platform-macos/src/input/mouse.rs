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
use cua_driver_core::{
    desktop_state::Dispatch, drag_path::DragPath, pacing, security_prompt::PromptInput,
};
use foreign_types::ForeignType;
use std::thread::sleep;
use std::time::{Duration, Instant};

use super::keyboard::{modifier_flags, with_global_modifier_keys};
use super::skylight::{set_integer_field, set_window_location};
use super::source::agent_event_source;
use super::strict_timer;
use crate::{
    ax::bindings::{copy_bool_attr, Ax},
    events::{AxSignal, AxWait},
    hid_activity::{session_button_down, session_event_count},
};

/// Bounds on the wait between a desktop click's warp and its press.
const WARP_SETTLE_CAP: Duration = Duration::from_millis(40);
const WARP_POLL: Duration = Duration::from_millis(2);
const WARP_TOLERANCE: f64 = 0.5;
/// Between a warp and each of the two moves after it: WindowServer can drop a
/// move posted in the same instant as the warp.
const WARP_MOVE_GAP: Duration = Duration::from_millis(6);
/// Between wheel notches: the rate at which a trackpad reports. An app that
/// falls behind adds the queued deltas up, so a shorter gap loses no distance.
const WHEEL_GAP: Duration = Duration::from_millis(8);

/// Before restoring the user's pointer or app, wait for Quartz to consume
/// the final up and, for a targeted gesture, for the app's main thread to
/// answer. These signals only pace cleanup and never confirm an action.
struct Release {
    button: PointerButton,
    count: u32,
    pid: i32,
    wait: AxWait<'static>,
}

impl Release {
    fn arm(button: PointerButton) -> Self {
        let pid = Dispatch::current().target().pid as i32;
        let wait = AxWait::arm(
            pid,
            &[
                AxSignal::FocusedElement,
                AxSignal::ValueChanged,
                AxSignal::Selection,
                AxSignal::KeyWindow,
            ],
        );
        let count = session_event_count(event_type(button, PointerKind::Up) as u32);
        Self {
            button,
            count,
            pid,
            wait,
        }
    }

    fn settle(self, cap: Duration) {
        let until = Instant::now() + cap;
        let kind = event_type(self.button, PointerKind::Up) as u32;
        wait_for_release(
            &self.wait,
            cap,
            self.count,
            || session_event_count(kind),
            || session_button_down(cg_button(self.button) as u32),
            || {
                self.pid <= 0
                    || Ax::app(self.pid).is_some_and(|app| {
                        app.read_until(until, |app| unsafe { copy_bool_attr(app, "AXFrontmost") })
                            .is_some()
                    })
            },
        );
    }
}

fn wait_for_release(
    wait: &AxWait<'_>,
    cap: Duration,
    armed: u32,
    count: impl Fn() -> u32,
    down: impl Fn() -> bool,
    responded: impl Fn() -> bool,
) -> bool {
    wait.until(cap, |_| {
        (count() != armed && !down() && responded()).then_some(())
    })
    .is_some()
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
/// `restore_cursor` puts the user's hardware cursor back after the events have
/// been queued, unless the desktop is the agent's own. `before_down` runs after the cursor warp settles, immediately
/// before the first mouse-down; an error from it cancels the click.
pub fn click_desktop(
    prompt: PromptInput,
    (x, y): (f64, f64),
    button: PointerButton,
    count: usize,
    modifiers: &[&str],
    restore_cursor: bool,
    before_down: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    click_desktop_with_windows(
        prompt,
        (x, y),
        button,
        count,
        modifiers,
        restore_cursor,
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
    restore_cursor: bool,
    before_down: &dyn Fn() -> anyhow::Result<()>,
    prechecked_windows: Option<&[crate::windows::WindowDescription]>,
) -> anyhow::Result<()> {
    match prechecked_windows {
        Some(windows) => crate::security_prompt::refuse_point_in(windows, prompt, x, y)?,
        None => crate::security_prompt::refuse_point(prompt, x, y)?,
    }
    let point = CGPoint::new(x, y);
    let source = agent_event_source()?;
    let cursor = || CGEvent::new(source.clone()).map(|event| event.location());
    // On a desktop of its own the agent has no user's pointer to put back.
    let direct = cua_driver_core::desktop_state::DesktopMode::foreground();
    let prior = (restore_cursor && !direct)
        .then(cursor)
        .transpose()
        .map_err(|_| anyhow::anyhow!("CGEvent::new failed"))?;
    // Warp the REAL cursor to the point first (the macOS peer of Linux XTest's
    // pointer warp). A synthetic MouseMoved event does not relocate the hardware
    // cursor, and AppKit hit-tests some clicks against the actual cursor
    // position, so without the warp the down/up can miss the target. Desktop
    // scope is the foreground modality, so moving the visible cursor is expected.
    Dispatch::current().admit()?;
    let _ = warp_cursor(point);
    // An isolated foreground step may need to restore another pointer.
    // A direct HID gesture uses the coordinates stamped on its own events.
    if !direct {
        // A synchronous Quartz location read normally observes the warp at once,
        // so the press goes ahead on the first read at the target. A display that
        // updates the location later is polled up to the old 40 ms bound.
        let started = Instant::now();
        let _ = pacing::wait_until_stable(
            WARP_SETTLE_CAP,
            WARP_POLL,
            Duration::ZERO,
            || cursor().is_ok_and(|location| cursor_at(location, point)),
            || started.elapsed(),
            strict_timer::wait,
        );
    }
    let _invalidate_frontmost = InvalidateFrontmostOnDrop;
    let mut release = None;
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
            // This can be the last admitted click even in a multi-click.
            if prior.is_some() {
                release = Some(Release::arm(button));
            }
            dispatch_mouse_event(PostRoute::Hid, 0, &up);
            if click_state < count {
                strict_timer::wait(pacing::multi_click_gap());
            }
        }
        Ok(())
    });

    // Let AppKit consume the up event before the pointer is restored. The
    // exact foreground guard remains active around this entire helper.
    if let Some(prior) = prior {
        if let Some(release) = release {
            release.settle(Duration::from_millis(40));
        }
        let _ = warp_cursor(prior);
    }
    result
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
    warp_cursor(point)
        .map_err(|error| anyhow::anyhow!("CGWarpMouseCursorPosition failed: {error:?}"))?;
    // Let WindowServer settle the warp first: a move posted in the same
    // instant was occasionally dropped (1 of 5 in the VM check). A second
    // move a moment later is harmless when the first one landed.
    for _ in 0..2 {
        strict_timer::wait(WARP_MOVE_GAP);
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
    move_cursor_desktop(x, y)?;
    strict_timer::wait(pacing::mouse_primer_settle());
    for tick in 0..ticks.max(1) {
        if tick != 0 {
            strict_timer::wait(WHEEL_GAP);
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

    /// `<time.h>`, macOS 10.12+; the `libc` crate does not declare it.
    fn clock_gettime_nsec_np(clock: libc::clockid_t) -> u64;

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
    /// The `CGEventSetWindowLocation` point, window-local as a real click
    /// carries it. AppKit takes it as `locationInWindow` unless the event is
    /// older than the window's last frame change; only then does it work the
    /// point out from the screen location.
    pub(super) location: (f64, f64),
    /// Field 58, the event's timestamp: [`gesture_time`] of the gesture's
    /// start, shared by all its events so WindowServer and Chromium coalesce
    /// them.
    pub(super) gesture_time: i64,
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

/// Field 0, `kCGMouseEventNumber`, of every pointer event posted to a pid: a
/// number WindowServer never raises a window for.
///
/// On a press in a window that is not key, AppKit asks WindowServer to order
/// that window front, passing the press's event number and timestamp.
/// WindowServer ignores the request unless the number is above that of the last
/// mouse-up it handled. It counts real clicks in a signed 16-bit field that
/// wraps, so only the lowest value is never above it; 0 is above a wrapped one.
/// The timestamp is no substitute: an old one only keeps the window behind the
/// last one clicked, and crashes Chromium (see [`gesture_time`]).
pub(super) const NEVER_RAISES: i64 = i16::MIN as i64;

/// Stamp `event` and post it to `pid` over `route`.
fn post_stamped(route: PostRoute, pid: i32, event: &CGEvent, stamp: Option<WindowStamp>) {
    let set = |field, value| set_integer_field(event.as_ptr().cast(), field, value);
    if let Some(stamp) = stamp {
        stamp_window(event, stamp.wid, stamp.location);
        set(1, stamp.click_state);
        set(3, stamp.button);
        set(7, stamp.subtype);
        set(58, stamp.gesture_time);
    }
    if !matches!(event.get_type(), CGEventType::ScrollWheel) {
        set(0, NEVER_RAISES);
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

/// Now, as an event timestamp: nanoseconds of uptime, the unit and clock of
/// `CGEventTimestamp`, which AppKit divides by 1e9 into `NSEvent.timestamp`.
/// Take it once per gesture (see [`WindowStamp::gesture_time`]). It has to be a
/// real time: a click that looks older than its page crashes Chromium's
/// renderer on a same-document navigation (#7292).
pub(crate) fn gesture_time() -> i64 {
    // SAFETY: takes a clock ID by value and has no other preconditions.
    unsafe { clock_gettime_nsec_np(libc::CLOCK_UPTIME_RAW) as i64 }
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
    subtype: i64,
    delay_after_ms: u64,
}

const OFF_SCREEN: (f64, f64) = (-1.0, -1.0);
/// The off-screen primer's window-local stamp. (-1, -1)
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
    fn chromium_primer(point: (f64, f64), local: (f64, f64)) -> [Self; 3] {
        let step = |kind, point, local, click_state, delay_after_ms| Self {
            kind,
            point,
            local,
            click_state,
            subtype: 3,
            delay_after_ms,
        };
        use PointerKind::*;
        [
            step(Move, point, local, 0, CHROMIUM_MOVE_SETTLE_MS),
            step(Down, OFF_SCREEN, PRIMER_WINDOW_LOCAL, 1, 1),
            step(
                Up,
                OFF_SCREEN,
                PRIMER_WINDOW_LOCAL,
                1,
                CHROMIUM_PRIMER_GAP_MS,
            ),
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
    subtype: i64,
    settle_ms: u64,
    hold_ms: u64,
    gap_ms: u64,
}

impl ClickRecipe {
    /// The Chromium-compatible background left click.
    const CHROMIUM: Self = Self {
        primer: true,
        subtype: 3,
        settle_ms: CHROMIUM_MOVE_SETTLE_MS,
        hold_ms: 1,
        gap_ms: 80,
    };

    /// A mouse's pacing. An NSButton's mouseDown enters a modal tracking loop
    /// that polls for the matching mouseUp, and too short a hold can race its
    /// first poll and drop the click.
    fn mouse(subtype: i64) -> Self {
        let ms = |duration: Duration| duration.as_millis() as u64;
        Self {
            primer: false,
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
    let step = |kind, click_state, delay_after_ms| PointerStep {
        kind,
        point,
        local,
        click_state,
        subtype: recipe.subtype,
        delay_after_ms,
    };
    let (mut steps, count) = if recipe.primer {
        let primer = PointerStep::chromium_primer(point, local);
        (primer.to_vec(), count.clamp(1, 2))
    } else {
        let settled = step(PointerKind::Move, 0, recipe.settle_ms);
        (vec![settled], count.max(1))
    };
    for pair in 1..=count {
        let gap = if pair < count { recipe.gap_ms } else { 0 };
        steps.push(step(PointerKind::Down, pair as i64, recipe.hold_ms));
        steps.push(step(PointerKind::Up, pair as i64, gap));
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
    /// See [`WindowStamp::gesture_time`].
    time: i64,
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
        let stamp = self.wid.map(|wid| WindowStamp {
            wid,
            location: step.local,
            gesture_time: self.time,
            click_state: step.click_state,
            button: button_number(button),
            subtype: step.subtype,
        });
        post_stamped(self.route, self.pid, &event, stamp);
        Ok(())
    }
}

/// Both edges use the same WindowServer gesture and target. A release
/// never takes a new input loan, including during session teardown.
pub(crate) fn post_button(button: &cua_driver_core::os::Button, down: bool) -> anyhow::Result<()> {
    let pid = button.target.pid.0 as i32;
    let wid = button.receiver as u32;
    anyhow::ensure!(
        matches!(
            crate::windows::resolve_window_owner(pid, wid),
            crate::windows::WindowOwner::SamePid
        ),
        "Pointer target no longer belongs to the app"
    );
    let gesture = Gesture {
        source: agent_event_source()?,
        route: background_route(),
        pid,
        wid: Some(wid),
        button: button_named(&button.name).ok_or_else(|| anyhow::anyhow!("Invalid button"))?,
        flags: CGEventFlags::CGEventFlagNull,
        time: button.gesture_time,
    };
    if down {
        Dispatch::current().admit()?;
    }
    gesture.post(&PointerStep {
        kind: if down {
            PointerKind::Down
        } else {
            PointerKind::Up
        },
        point: button.screen,
        local: button.local,
        click_state: 1,
        subtype: 3,
        delay_after_ms: 0,
    })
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
        (PointerButton::Left, None, _) => {
            (PostRoute::SkyLightAndPublic, ClickRecipe::mouse(3), count)
        }
        (PointerButton::Left, _, PidClick::Foreground) => {
            (PostRoute::PublicPid, ClickRecipe::mouse(3), count)
        }
        (PointerButton::Left, _, PidClick::JavaAwt) => {
            (background_route(), ClickRecipe::mouse(0), count)
        }
        (PointerButton::Left, _, PidClick::Background) => {
            (background_route(), ClickRecipe::CHROMIUM, count)
        }
        (PointerButton::Right, _, PidClick::JavaAwt) => {
            (background_route(), ClickRecipe::mouse(0), 1)
        }
        // Posting a right click through both transports delivered it to an
        // AppKit view twice: down, down, up, up (#4679).
        _ => (background_route(), ClickRecipe::mouse(3), 1),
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
        time: gesture_time(),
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

/// A press-drag-release through two or more ordered waypoints.
#[derive(Clone)]
pub struct Drag<'a> {
    pub waypoints: Vec<Aim>,
    pub duration_ms: u64,
    pub steps: usize,
    pub modifiers: &'a [&'a str],
    pub button: PointerButton,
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
/// Every event is posted exactly once. `origin` is the window's screen origin,
/// which makes each point's stamp window-local (see [`WindowStamp::location`]).
fn background_drag_plan(
    waypoints: &[(f64, f64)],
    steps: usize,
    duration_ms: u64,
    origin: (f64, f64),
) -> Vec<PointerStep> {
    let path = DragPath::through(waypoints.to_vec(), steps);
    let (from, to) = (path.start(), path.end());
    let pause = path.pause(Duration::from_millis(duration_ms)).as_millis() as u64;
    let local = |(x, y): (f64, f64)| (x - origin.0, y - origin.1);
    // A plain mouse drag (subtype 0), like the foreground drag.
    let step = |kind, point, delay_after_ms| PointerStep {
        kind,
        point,
        local: local(point),
        click_state: 1,
        subtype: 0,
        delay_after_ms,
    };
    let mut plan = PointerStep::chromium_primer(from, local(from)).to_vec();
    // A short hold before the first drag lets drag sources (NSTableView,
    // Chromium pointer capture) arm their tracking.
    plan.push(step(PointerKind::Down, from, 30));
    plan.extend(
        path.points()
            .map(|point| step(PointerKind::Dragged, point, pause)),
    );
    // The last drag lands on the drop point; give the target one run-loop turn
    // to process it before the release.
    if let Some(last) = plan.last_mut() {
        last.delay_after_ms = pause.max(50);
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
    anyhow::ensure!(
        drag.waypoints.len() >= 2,
        "a background drag needs at least two waypoints"
    );
    let from = drag.waypoints[0].screen;
    let to = drag.waypoints.last().expect("at least 2 waypoints").screen;
    let (wid, local) = drag.waypoints[0].window.ok_or_else(|| {
        anyhow::anyhow!("a background drag needs the exact target window (window_id)")
    })?;
    let origin = (from.0 - local.0, from.1 - local.1);
    let gesture = Gesture {
        source: agent_event_source()?,
        route: background_route(),
        pid,
        wid: Some(wid),
        button: drag.button,
        flags: modifier_flags(drag.modifiers),
        time: gesture_time(),
    };
    let screen_points: Vec<(f64, f64)> = drag.waypoints.iter().map(|aim| aim.screen).collect();
    let plan = background_drag_plan(&screen_points, drag.steps, drag.duration_ms, origin);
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
/// via [`super::skylight::ForegroundHold`], so every event is posted unstamped in
/// screen space through `PostRoute::Hid` (`pid = 0`). Calling
/// `CGDisplayWarpMouseCursorPosition` during a drag suppresses motion deltas on
/// physical displays and misplaces the cursor on off-console/headless macOS
/// WindowServer sessions; instead, a leading `MouseMoved` event followed by a
/// settle positions the pointer before press, and each `Dragged` event carries
/// per-step integer `MOUSE_EVENT_DELTA_X`/`MOUSE_EVENT_DELTA_Y` values.
/// `observe` gets every pointer position, so the cursor overlay follows the
/// same path and cadence. `before_down` runs right before the button goes down;
/// an error from it cancels the drag.
pub fn drag_foreground(
    prompt: PromptInput,
    drag: Drag<'_>,
    mut observe: impl FnMut(f64, f64),
    before_down: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        drag.waypoints.len() >= 2,
        "a foreground drag needs at least two waypoints"
    );
    let screen_points: Vec<(f64, f64)> = drag.waypoints.iter().map(|aim| aim.screen).collect();
    // Every waypoint is checked so neither the press, an interior waypoint, nor
    // the release can land on a security prompt.
    crate::security_prompt::refuse_points(prompt, &screen_points)?;
    let from = screen_points[0];
    let path = DragPath::through(screen_points, drag.steps);
    let step_delay = path.pause(Duration::from_millis(drag.duration_ms));

    let _invalidate_frontmost = InvalidateFrontmostOnDrop;
    let mut release = None;
    with_global_modifier_keys(drag.modifiers, |flags| {
        let dispatch = Dispatch::current();
        play_drag(
            foreground_drag_events(from, path),
            || dispatch.admit(),
            |spec| {
                let point = CGPoint::new(spec.point.0, spec.point.1);
                match spec.kind {
                    PointerKind::Down => before_down()?,
                    PointerKind::Up => sleep(Duration::from_millis(50)),
                    _ => {}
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
                } else if spec.kind == PointerKind::Up {
                    release = Some(Release::arm(button));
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
    if let Some(release) = release {
        release.settle(Duration::from_millis(100));
    }
    Ok(())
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

fn foreground_drag_events(from: (f64, f64), path: DragPath) -> Vec<ForegroundDragEvent> {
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
    for point in path.points() {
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
        point: path.at(1.0),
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
/// `ticks` discrete wheel events are posted (one per notch), [`WHEEL_GAP`]
/// apart, mirroring the keystroke path's `amount` repetitions.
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
        gesture_time: gesture_time(),
        click_state: 0,
        button: 0,
        subtype: 3,
    });
    post_stamped(PostRoute::SkyLightAndPublic, pid, &moved, stamp);
    strict_timer::wait(pacing::mouse_primer_settle());

    for tick in 0..ticks.max(1) {
        if tick != 0 {
            strict_timer::wait(WHEEL_GAP);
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
        warps: usize,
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
        /// Field 0 (`kCGMouseEventNumber`), parallel to `posted`.
        event_numbers: Vec<i64>,
    }

    thread_local! {
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    }

    pub(super) struct Capture;

    impl Capture {
        /// Start capturing on this thread, with the SkyLight SPI reported as
        /// present or absent.
        pub(super) fn start(skylight_available: bool) -> Self {
            STATE.with(|state| {
                *state.borrow_mut() = Some(State {
                    skylight_available,
                    posted: Vec::new(),
                    pids: Vec::new(),
                    warps: 0,
                    modifiers: Vec::new(),
                    window_routing: Vec::new(),
                    target_pids: Vec::new(),
                    click_states: Vec::new(),
                    deltas: Vec::new(),
                    locations: Vec::new(),
                    event_numbers: Vec::new(),
                });
            });
            Self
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

        pub(super) fn event_numbers(&self) -> Vec<i64> {
            STATE.with(|state| state.borrow().as_ref().unwrap().event_numbers.clone())
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            STATE.with(|state| *state.borrow_mut() = None);
        }
    }

    /// Record a cursor warp when a capture is active; returns whether it did.
    pub(super) fn record_warp(_point: core_graphics::geometry::CGPoint) -> bool {
        STATE.with(|state| {
            let mut state = state.borrow_mut();
            let Some(state) = state.as_mut() else {
                return false;
            };
            state.warps += 1;
            true
        })
    }

    impl Capture {
        pub(super) fn warps(&self) -> usize {
            STATE.with(|state| state.borrow().as_ref().map_or(0, |state| state.warps))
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
            state.event_numbers.push(event.get_integer_value_field(0));
            true
        })
    }
}

#[cfg(test)]
mod tests {
    use super::post_sink::{Capture, Posted};
    use super::*;

    const AT: (f64, f64) = (100.0, 100.0);

    #[test]
    fn release_requires_a_new_up_a_released_button_and_an_app_reply() {
        let signals = crate::events::AxSignals::new();
        let wait = signals.arm(42, &[AxSignal::ValueChanged]);
        signals.notify(42, AxSignal::ValueChanged);
        let ready = |count, down, replied| {
            wait_for_release(
                &wait,
                Duration::ZERO,
                u32::MAX,
                || count,
                || down,
                || replied,
            )
        };
        assert!(!ready(u32::MAX, false, true));
        assert!(!ready(0, true, true));
        assert!(!ready(0, false, false));
        // A wrapped Quartz counter is still a new event.
        assert!(ready(0, false, true));
    }

    fn in_window() -> Aim {
        Aim::in_window(7, AT, (10.0, 10.0))
    }

    fn click(aim: Aim, button: PointerButton, delivery: PidClick) {
        assert!(click_pid(1, aim, button, 1, delivery, &|| true).unwrap());
    }

    fn drag(from: Aim, to: Aim) -> Drag<'static> {
        Drag {
            waypoints: vec![from, to],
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
                        false,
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
            foreground_drag_events((1., 1.), DragPath::new((1., 1.), (9., 9.), 4)),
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
            assert_ne!(fields[3], 0, "window stamps require a gesture time");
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

    /// WindowServer raises a pressed window only for an event number above the
    /// last mouse-up's, a wrapping signed 16-bit count.
    #[test]
    fn pointer_events_posted_to_a_pid_never_ask_for_their_window_to_be_raised() {
        let numbers = |post: &dyn Fn()| {
            let capture = Capture::start(true);
            post();
            capture.event_numbers()
        };
        for delivery in [
            PidClick::Background,
            PidClick::JavaAwt,
            PidClick::Foreground,
        ] {
            for aim in [in_window(), Aim::desktop(AT.0, AT.1)] {
                let clicked = numbers(&|| {
                    click_pid(1, aim, PointerButton::Left, 2, delivery, &|| true).unwrap();
                });
                assert!(!clicked.is_empty());
                assert!(
                    clicked.iter().all(|n| *n == i64::from(i16::MIN)),
                    "{delivery:?}: {clicked:?}"
                );
            }
        }
        let dragged = numbers(&|| {
            let path = window_drag((100.0, 100.0), (200.0, 100.0), 2);
            drag_background(42, path, |_, _| {}, || false).unwrap();
        });
        assert_eq!(dragged, [i64::from(i16::MIN); 7]);
    }

    /// Field 58 is the event's timestamp, so the value a gesture's events share
    /// has to be a real uptime: Chromium's renderer crashes on a click that
    /// looks older than its page (#7292).
    #[test]
    fn a_gestures_events_share_its_start_as_their_uptime_timestamp() {
        extern "C" {
            fn CGEventGetTimestamp(event: core_graphics::sys::CGEventRef) -> u64;
        }
        // Read apart from `gesture_time`, so a wrong clock or unit there fails.
        let uptime = || {
            let mut now = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            assert_eq!(
                unsafe { libc::clock_gettime(libc::CLOCK_UPTIME_RAW, &mut now) },
                0
            );
            now.tv_sec * 1_000_000_000 + now.tv_nsec
        };
        let capture = Capture::start(true);
        let before = uptime();
        let double = click_pid(
            1,
            in_window(),
            PointerButton::Left,
            2,
            PidClick::Background,
            &|| true,
        );
        assert!(double.unwrap());
        let after = uptime();
        let times: Vec<_> = capture
            .window_routing()
            .iter()
            .map(|fields| fields[3])
            .collect();
        assert_eq!(times.len(), 7, "the primer's three events and two pairs");
        assert!(
            times.iter().all(|time| *time == times[0]),
            "one gesture, one timestamp: {times:?}"
        );
        assert!(
            (before..=after).contains(&times[0]),
            "{} is not an uptime in {before}..={after}",
            times[0]
        );

        let event = CGEvent::new(agent_event_source().unwrap()).unwrap();
        event.set_integer_value_field(58, times[0]);
        assert_eq!(
            unsafe { CGEventGetTimestamp(event.as_ptr()) },
            times[0] as u64,
            "field 58 is the event's timestamp"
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
        let frame = crate::os::px_frame::WindowPxFrame {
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
                (Move, screen, local, 0, 15),
                (Down, OFF_SCREEN, (-10_000.0, -10_000.0), 1, 1),
                (Up, OFF_SCREEN, (-10_000.0, -10_000.0), 1, 100),
                (Down, screen, local, 1, 1),
                (Up, screen, local, 1, 0),
            ]
            .map(
                |(kind, point, local, click_state, delay_after_ms)| PointerStep {
                    kind,
                    point,
                    local,
                    click_state,
                    subtype: 3,
                    delay_after_ms,
                }
            )
        );
    }

    #[test]
    fn foreground_drag_plan_is_one_coherent_gesture() {
        let events =
            foreground_drag_events((10.0, 20.0), DragPath::new((10.0, 20.0), (40.0, 80.0), 3));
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
        let events = foreground_drag_events((1.0, 2.0), DragPath::new((1.0, 2.0), (3.0, 4.0), 0));
        assert_eq!(events.len(), 4);
        assert_eq!(events[2].kind, PointerKind::Dragged);
        assert_eq!(events[2].point, (3.0, 4.0));
        assert_eq!(events[2].delta, (2, 2));
        assert_eq!(events[3].delta, (0, 0));
    }

    #[test]
    fn foreground_drag_posts_unstamped_hid_events_with_deltas_and_no_cursor_warps() {
        for path in [
            window_drag((10.0, 20.0), (40.0, 80.0), 3),
            Drag {
                steps: 3,
                ..drag(Aim::desktop(10.0, 20.0), Aim::desktop(40.0, 80.0))
            },
        ] {
            let capture = Capture::start(true);
            let mut observed = Vec::new();
            let observe = |x, y| observed.push((x, y));
            drag_foreground(PromptInput::Allow, path, observe, &|| Ok(())).unwrap();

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
        let events = foreground_drag_events((0.0, 0.0), DragPath::new((0.0, 0.0), (10.0, -5.0), 3));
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
        let single = foreground_drag_events(
            (-1e20, -1e20),
            DragPath::new((-1e20, -1e20), (1e20, 1e20), 1),
        );
        assert_eq!(single.len(), 4);
        assert_eq!(single[0].delta, (0, 0));
        assert_eq!(single[1].delta, (0, 0));
        assert_eq!(single[2].kind, PointerKind::Dragged);
        assert_eq!(single[2].delta, (i64::MAX, i64::MAX));
        assert_eq!(single[3].delta, (0, 0));

        let multi = foreground_drag_events(
            (-1e20, -1e20),
            DragPath::new((-1e20, -1e20), (1e20, 1e20), 3),
        );
        let deltas: Vec<_> = multi
            .iter()
            .filter(|event| event.kind == PointerKind::Dragged)
            .map(|event| event.delta)
            .collect();
        assert_eq!(deltas, [(0, 0), (i64::MAX, i64::MAX), (0, 0)]);

        let reverse =
            foreground_drag_events((1e20, 1e20), DragPath::new((1e20, 1e20), (-1e20, -1e20), 1));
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
            ..ClickRecipe::mouse(0)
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

    /// The gap keeps each move clear of the warp, which can swallow one.
    #[test]
    fn a_pointer_move_is_posted_twice_after_its_warp() {
        let capture = Capture::start(true);
        let started = Instant::now();
        move_cursor_desktop(163.0, 159.0).unwrap();
        assert!(started.elapsed() >= WARP_MOVE_GAP * 2);
        assert_eq!(capture.warps(), 1);
        let moved = Posted::new("MouseMoved", PostRoute::Hid, 0);
        assert_eq!(capture.posted(), [moved.clone(), moved]);
        assert_eq!(capture.locations(), [(163.0, 159.0); 2]);
    }

    #[test]
    fn a_scroll_posts_every_notch_apart() {
        let capture = Capture::start(true);
        let started = Instant::now();
        scroll_wheel_at(1, in_window(), -120, 0, 4).unwrap();
        assert!(started.elapsed() >= WHEEL_GAP * 3);
        let posted = capture.posted();
        assert_eq!(posted.len(), 5, "one move and four notches: {posted:?}");
        assert_eq!(posted[0].event, "MouseMoved");
        assert!(posted[1..].iter().all(|post| post.event == "ScrollWheel"));
    }

    /// A process-posted wheel stops in the app, so a helper's part needs every event on the HID tap.
    #[test]
    fn a_real_scroll_moves_the_pointer_and_posts_every_event_through_hid() {
        let capture = Capture::start(true);
        scroll_wheel_desktop(PromptInput::Allow, 163.0, 159.0, -600, 0, 2).unwrap();
        assert_eq!(capture.warps(), 1);
        let moved = Posted::new("MouseMoved", PostRoute::Hid, 0);
        let posted = capture.posted();
        assert_eq!(posted[..2], [moved.clone(), moved]);
        assert_eq!(posted.len(), 4, "{posted:?}");
        let wheel = |post: &Posted| post.event == "ScrollWheel" && post.route == PostRoute::Hid;
        assert!(posted[2..].iter().all(wheel), "{posted:?}");
    }

    #[tokio::test]
    async fn only_a_borrowed_desktop_gets_its_pointer_back() {
        use cua_driver_core::desktop_state::DesktopMode;
        for (mode, warps) in [(DesktopMode::Background, 2), (DesktopMode::Foreground, 1)] {
            mode.scope(async {
                let capture = Capture::start(true);
                let (allow, left) = (PromptInput::Allow, PointerButton::Left);
                click_desktop(allow, (5.0, 5.0), left, 1, &[], true, &|| Ok(())).unwrap();
                assert_eq!(capture.warps(), warps, "{mode:?}");
            })
            .await;
        }
    }

    /// A window that is no longer on top takes no press, and no click is
    /// reported.
    #[test]
    fn a_failed_check_before_the_press_leaves_only_the_pointer_move() {
        let capture = Capture::start(true);
        let (allow, left) = (PromptInput::Allow, PointerButton::Left);
        let covered = || -> anyhow::Result<()> { anyhow::bail!("another window lies over it") };
        let sent = click_desktop(allow, (5.0, 5.0), left, 2, &[], false, &covered);
        assert!(sent.unwrap_err().to_string().contains("lies over"));
        assert_eq!(
            capture.posted(),
            [Posted::new("MouseMoved", PostRoute::Hid, 0)]
        );
    }

    #[test]
    fn a_failed_check_before_a_drag_never_presses_the_button() {
        let capture = Capture::start(true);
        let path = window_drag((5.0, 5.0), (6.0, 6.0), 1);
        let outside = || -> anyhow::Result<()> { anyhow::bail!("the drop point is outside") };
        let sent = drag_foreground(PromptInput::Allow, path, |_, _| {}, &outside);
        assert!(sent.unwrap_err().to_string().contains("outside"));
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
        let plan = background_drag_plan(&[(100.0, 200.0), (300.0, 100.0)], 4, 400, (0.0, 0.0));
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
            assert_eq!(step.click_state, 1);
        }
        assert_eq!(plan[4].delay_after_ms, 100);
        assert!(
            plan[7].delay_after_ms >= 50,
            "the drop point settles before release"
        );
    }

    #[test]
    fn background_drag_plan_follows_multipoint_waypoints_with_single_press_and_release() {
        use PointerKind::*;
        let plan = background_drag_plan(
            &[(0.0, 0.0), (100.0, 0.0), (100.0, 100.0)],
            4,
            400,
            (0.0, 0.0),
        );
        let gesture: Vec<_> = plan[3..]
            .iter()
            .map(|step| (step.kind, step.point))
            .collect();
        assert_eq!(
            gesture,
            [
                (Down, (0.0, 0.0)),
                (Dragged, (50.0, 0.0)),
                (Dragged, (100.0, 0.0)),
                (Dragged, (100.0, 50.0)),
                (Dragged, (100.0, 100.0)),
                (Up, (100.0, 100.0)),
            ]
        );
    }

    #[test]
    fn background_drag_stamps_window_local_points() {
        // A window at (170, 194): a screen-point stamp at (270, 294) lands at
        // (270, 294) inside the window, not (100, 100), once the event's time
        // is real.
        let origin = (170.0, 194.0);
        let plan = |origin| background_drag_plan(&[(270.0, 294.0), (370.0, 394.0)], 2, 0, origin);
        let stamps: Vec<_> = plan(origin)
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
        let at_zero = plan((0.0, 0.0));
        assert_eq!(
            [at_zero[1].local, at_zero[2].local],
            [(-10_000.0, -10_000.0); 2],
            "a window at (0, 0) still gets the window-local primer stamp"
        );
    }

    #[test]
    fn background_drag_plan_keeps_one_drag_for_zero_steps() {
        let plan = background_drag_plan(&[(0.0, 0.0), (10.0, 0.0)], 0, 0, (0.0, 0.0));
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
            assert_eq!(fields[3], gesture, "every event carries one gesture time");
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
        use crate::security_prompt::fixture::PromptShown;
        use cua_driver_core::os::{Refusal, RefusalCode};
        type Primitive = fn(PromptInput) -> anyhow::Result<()>;
        let primitives: [(&str, Primitive); 5] = [
            ("click_desktop", |prompt| {
                let right = PointerButton::Right;
                click_desktop(prompt, (5.0, 5.0), right, 1, &[], false, &|| Ok(()))
            }),
            ("click_desktop (restoring the cursor)", |prompt| {
                let middle = PointerButton::Middle;
                click_desktop(prompt, (5.0, 5.0), middle, 1, &[], true, &|| Ok(()))
            }),
            ("scroll_wheel_desktop", |prompt| {
                scroll_wheel_desktop(prompt, 5.0, 5.0, -12, 0, 1)
            }),
            ("drag_foreground", |prompt| {
                let path = drag(Aim::desktop(5.0, 5.0), Aim::desktop(6.0, 6.0));
                drag_foreground(prompt, path, |_, _| {}, &|| Ok(()))
            }),
            ("drag_foreground (window)", |prompt| {
                let path = window_drag((5.0, 5.0), (6.0, 6.0), 1);
                drag_foreground(prompt, path, |_, _| {}, &|| Ok(()))
            }),
        ];
        let _prompt = PromptShown::start();
        for (name, primitive) in primitives {
            let capture = Capture::start(true);
            let error = primitive(PromptInput::Refuse).expect_err(name);
            let refusal = Refusal::from(error);
            assert!(
                refusal.is(RefusalCode::SecurityPromptProtected),
                "{name}: {refusal}"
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
        use crate::security_prompt::fixture::PromptShown;
        use cua_driver_core::os::{Refusal, RefusalCode};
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
                let result = drag_foreground(PromptInput::Refuse, path, |_, _| {}, &|| Ok(()));
                let error = result.expect_err("a drag onto or off a prompt is refused");
                assert!(Refusal::from(error).is(RefusalCode::SecurityPromptProtected));
                assert!(capture.posted().is_empty(), "{from:?}->{to:?} posted");
                assert_eq!(capture.warps(), 0);
            }
        }
        // Clear of the prompt at both ends, the drag goes out.
        let capture = Capture::start(true);
        drag_foreground(
            PromptInput::Refuse,
            drag(Aim::desktop(10.0, 10.0), Aim::desktop(20.0, 20.0)),
            |_, _| {},
            &|| Ok(()),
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

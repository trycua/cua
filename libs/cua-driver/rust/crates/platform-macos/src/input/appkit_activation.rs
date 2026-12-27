// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background input for apps that drop events while they believe they are
//! inactive: GTK 3 on Quartz (GnuCash, GIMP, Inkscape builds).
//!
//! GDK's Quartz backend checks `[NSApp isActive]` when a mouse-down arrives.
//! While the app is inactive it calls `[NSApp activateIgnoringOtherApps:YES]`
//! and drops the event (`gdk/quartz/gdkevents-quartz.c`, gtk-3-24), so a
//! background click raises the app and takes the user's focus instead of
//! landing. Its keys are routed through `[nsevent window]`, which an inactive
//! app does not have.
//!
//! AppKit flips `NSApp.active` when it receives an `NSEventTypeAppKitDefined`
//! event with subtype `NSEventSubtypeApplicationActivated`. Posting that event
//! to the target pid alone makes the app believe it is active while
//! WindowServer's front process stays the user's: the target's `AXFrontmost`
//! turns true, the user's window keeps key, and nothing is raised. Subtype
//! `NSEventSubtypeApplicationDeactivated` undoes it.
//!
//! While active, GDK takes mouse events built as
//! `NSEvent mouseEventWithType:…windowNumber:` and converted with `.CGEvent`.
//! Plain `CGEventCreateMouseEvent` events are still dropped: GDK looks up the
//! event's window through the NSEvent's window number, which only the NSEvent
//! constructor fills in.
//!
//! GDK often repaints only when the next event wakes its run loop, so the
//! effect of a click can be missing from a screenshot taken right after it
//! (#8034). The click ends with a trailing mouse move to the same point,
//! which changes nothing in the app and flushes that repaint.
//!
//! [`ActivationLease`] holds the activated state for one app across the
//! actions of a burst and posts the deactivation when the burst goes quiet,
//! so the app is never left believing it is active.

use crate::focus::focus_state;
use crate::focus::held_app::{ActivationLease, AppActivation, NotActivated};
use cua_driver_core::desktop_state::check_abort;
use std::time::Duration;

/// `NSEventTypeAppKitDefined`.
const APPKIT_DEFINED: u64 = 13;
/// `NSEventSubtypeApplicationActivated`.
const SUBTYPE_ACTIVATED: i16 = 1;
/// `NSEventSubtypeApplicationDeactivated`.
const SUBTYPE_DEACTIVATED: i16 = 2;
struct AppKit;

impl AppActivation for AppKit {
    fn post(&self, pid: i32, window_id: u32, active: bool) {
        let subtype = if active {
            SUBTYPE_ACTIVATED
        } else {
            SUBTYPE_DEACTIVATED
        };
        post_appkit_event(pid, window_id, subtype);
    }

    fn confirmed(&self, pid: i32) -> bool {
        ax_frontmost(pid) == Some(true)
    }
}

/// Activate `pid` through `window_id` for one action, or join its confirmed
/// activation. When it cannot be confirmed no input may be sent, because GDK
/// would activate itself and raise the app.
pub fn hold_active(pid: i32, window_id: u32) -> Result<ActivationLease, String> {
    focus_state()
        .hold_active(&AppKit, pid, window_id)
        .map_err(|error| match error {
            NotActivated::Busy => format!(
                "pid {pid} could not be made active: another app's background input \
                 through the AppKit activation route did not finish in time"
            ),
            NotActivated::Unconfirmed => format!(
                "pid {pid} did not report itself active after the AppKit activation event \
                 (AXFrontmost stayed false), so no input was sent: its toolkit would have raised \
                 the app instead"
            ),
            NotActivated::Stopped => {
                "the person stopped the agent, so no input was sent".to_owned()
            }
        })
}

/// Mark an event made from an `NSEvent`, which has no source of ours, as the
/// driver's.
#[cfg(target_os = "macos")]
unsafe fn tag(event: *mut std::ffi::c_void) {
    CGEventSetIntegerValueField(
        event,
        core_graphics::event::EventField::EVENT_SOURCE_USER_DATA,
        crate::input::source::AGENT_EVENT_SOURCE_USER_DATA,
    );
}

/// Post the AppKit activation or deactivation event to `pid` only.
#[cfg(target_os = "macos")]
fn post_appkit_event(pid: i32, window_id: u32, subtype: i16) {
    use objc2::{class, msg_send, runtime::AnyObject};
    use objc2_foundation::NSPoint;
    unsafe {
        objc2::rc::autoreleasepool(|_| {
            let event: *mut AnyObject = msg_send![class!(NSEvent),
                otherEventWithType: APPKIT_DEFINED
                location: NSPoint { x: 0.0, y: 0.0 }
                modifierFlags: 0u64
                timestamp: 0.0_f64
                windowNumber: window_id as isize
                context: std::ptr::null::<AnyObject>()
                subtype: subtype
                data1: 0isize
                data2: 0isize
            ];
            if event.is_null() {
                return;
            }
            let cg: *mut std::ffi::c_void = msg_send![event, CGEvent];
            if !cg.is_null() {
                tag(cg);
                crate::input::skylight::invalidate_primed_key_windows_for_pid(pid);
                CGEventPostToPid(pid, cg);
                crate::input::skylight::invalidate_primed_key_windows_for_pid(pid);
                crate::apps::invalidate_frontmost_pid_cache();
            }
        });
    }
}

#[cfg(not(target_os = "macos"))]
fn post_appkit_event(_pid: i32, _window_id: u32, _subtype: i16) {}

fn ax_frontmost(pid: i32) -> Option<bool> {
    let app = crate::ax::bindings::Ax::app(pid)?;
    unsafe { crate::ax::bindings::copy_bool_attr(*app, "AXFrontmost") }
}

/// Mouse event kinds the GDK route builds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseKind {
    Moved,
    LeftDown,
    LeftUp,
}

impl MouseKind {
    /// `NSEventType` raw value.
    fn ns_type(self) -> u64 {
        match self {
            Self::LeftDown => 1,
            Self::LeftUp => 2,
            Self::Moved => 5,
        }
    }
}

/// One event of a click as the GDK route posts it: the window-local point in
/// AppKit's bottom-left window coordinates, the click count and the pressure.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PlannedMouseEvent {
    kind: MouseKind,
    /// AppKit window coordinates (bottom-left origin), for the NSEvent.
    window_point: (f64, f64),
    /// The same point with a top-left origin, for `CGEventSetWindowLocation`.
    local: (f64, f64),
    click_count: i64,
    pressure: f32,
}

/// The click as events: a move to the point, `count` down/up pairs, then a
/// trailing move to the same point that wakes GDK's run loop so it repaints
/// the click's effect before the next screenshot.
/// `local` is the top-left window-local point and `window_height` the window
/// frame's height, both in points.
fn click_plan(local: (f64, f64), window_height: f64, count: usize) -> Vec<PlannedMouseEvent> {
    let window_point = (local.0, window_height - local.1);
    let mut plan = vec![PlannedMouseEvent {
        kind: MouseKind::Moved,
        window_point,
        local,
        click_count: 0,
        pressure: 0.0,
    }];
    for n in 1..=count.max(1) as i64 {
        plan.push(PlannedMouseEvent {
            kind: MouseKind::LeftDown,
            window_point,
            local,
            click_count: n,
            pressure: 1.0,
        });
        plan.push(PlannedMouseEvent {
            kind: MouseKind::LeftUp,
            window_point,
            local,
            click_count: n,
            pressure: 0.0,
        });
    }
    plan.push(PlannedMouseEvent {
        kind: MouseKind::Moved,
        window_point,
        local,
        click_count: 0,
        pressure: 0.0,
    });
    plan
}

/// Gap after each posted event; GDK coalesces closer events. The gap before
/// the trailing move also lets GDK queue the repaint the move then flushes.
const EVENT_GAP: Duration = Duration::from_millis(60);

/// Click `count` times at window-local `local` (top-left origin, points) of
/// `window_id`, with `screen` the same point in screen coordinates. The
/// caller holds `pid` active through [`hold_active`].
#[cfg(target_os = "macos")]
pub fn click(
    pid: i32,
    window_id: u32,
    screen: (f64, f64),
    local: (f64, f64),
    window_height: f64,
    count: usize,
) -> anyhow::Result<()> {
    play(
        click_plan(local, window_height, count),
        check_abort,
        |event| {
            post_ns_mouse_event(pid, window_id, screen, event)?;
            std::thread::sleep(EVENT_GAP);
            Ok(())
        },
    )
}

/// Post a click's events, asking `admit` before each one but a release: a
/// button that went down comes up, whatever happened since.
fn play(
    plan: Vec<PlannedMouseEvent>,
    admit: impl Fn() -> anyhow::Result<()>,
    mut post: impl FnMut(PlannedMouseEvent) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    for event in plan {
        if event.kind != MouseKind::LeftUp {
            admit()?;
        }
        post(event)?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn post_ns_mouse_event(
    pid: i32,
    window_id: u32,
    screen: (f64, f64),
    event: PlannedMouseEvent,
) -> anyhow::Result<()> {
    use objc2::{class, msg_send, runtime::AnyObject};
    use objc2_foundation::NSPoint;
    let posted = unsafe {
        objc2::rc::autoreleasepool(|_| {
            let process_info: *mut AnyObject = msg_send![class!(NSProcessInfo), processInfo];
            let uptime: f64 = msg_send![process_info, systemUptime];
            let ns_event: *mut AnyObject = msg_send![class!(NSEvent),
                mouseEventWithType: event.kind.ns_type()
                location: NSPoint { x: event.window_point.0, y: event.window_point.1 }
                modifierFlags: 0u64
                timestamp: uptime
                windowNumber: window_id as isize
                context: std::ptr::null::<AnyObject>()
                eventNumber: 0isize
                clickCount: event.click_count as isize
                pressure: event.pressure
            ];
            if ns_event.is_null() {
                return false;
            }
            let cg: *mut std::ffi::c_void = msg_send![ns_event, CGEvent];
            if cg.is_null() {
                return false;
            }
            CGEventSetLocation(cg, screen.0, screen.1);
            crate::input::skylight::set_window_location(cg, event.local.0, event.local.1);
            CGEventSetIntegerValueField(cg, WINDOW_UNDER_POINTER, window_id as i64);
            CGEventSetIntegerValueField(cg, WINDOW_UNDER_POINTER_THAT_CAN_HANDLE, window_id as i64);
            tag(cg);
            crate::input::skylight::invalidate_primed_key_windows_for_pid(pid);
            CGEventPostToPid(pid, cg);
            crate::input::skylight::invalidate_primed_key_windows_for_pid(pid);
            crate::apps::invalidate_frontmost_pid_cache();
            true
        })
    };
    if posted {
        Ok(())
    } else {
        anyhow::bail!("NSEvent could not build the {:?} event", event.kind)
    }
}

/// `kCGMouseEventWindowUnderMousePointer`.
const WINDOW_UNDER_POINTER: u32 = 91;
/// `kCGMouseEventWindowUnderMousePointerThatCanHandleThisEvent`.
const WINDOW_UNDER_POINTER_THAT_CAN_HANDLE: u32 = 92;

#[cfg(target_os = "macos")]
extern "C" {
    fn CGEventPostToPid(pid: i32, event: *mut std::ffi::c_void);
    fn CGEventSetLocation(event: *mut std::ffi::c_void, x: f64, y: f64);
    fn CGEventSetIntegerValueField(event: *mut std::ffi::c_void, field: u32, value: i64);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_click_is_counted_down_up_pairs_between_moves_in_appkit_window_coordinates() {
        let plan = click_plan((90.0, 166.0), 800.0, 2);
        let kinds: Vec<_> = plan.iter().map(|e| (e.kind, e.click_count)).collect();
        assert_eq!(
            kinds,
            vec![
                (MouseKind::Moved, 0),
                (MouseKind::LeftDown, 1),
                (MouseKind::LeftUp, 1),
                (MouseKind::LeftDown, 2),
                (MouseKind::LeftUp, 2),
                (MouseKind::Moved, 0),
            ]
        );
        assert!(plan
            .iter()
            .all(|e| e.window_point == (90.0, 634.0) && e.local == (90.0, 166.0)));
        assert_eq!(plan[1].pressure, 1.0);
        assert_eq!(plan[2].pressure, 0.0);
    }

    #[test]
    fn a_zero_count_still_clicks_once() {
        assert_eq!(click_plan((1.0, 1.0), 10.0, 0).len(), 4);
    }

    #[test]
    fn a_click_ends_with_a_trailing_move_that_flushes_the_gdk_repaint() {
        // GDK repaints a background click's effect only when the next event
        // wakes its run loop (#8034): the last event must be a move to the
        // clicked point, after the final button-up, with no button held.
        let plan = click_plan((12.0, 30.0), 200.0, 1);
        let last = plan.last().unwrap();
        assert_eq!(last.kind, MouseKind::Moved);
        assert_eq!(plan[plan.len() - 2].kind, MouseKind::LeftUp);
        assert_eq!(
            (last.local, last.window_point),
            ((12.0, 30.0), (12.0, 170.0))
        );
        assert_eq!((last.click_count, last.pressure), (0, 0.0));
    }

    #[test]
    fn a_stopped_click_still_lets_go_of_the_button() {
        let posted = std::cell::RefCell::new(Vec::new());
        let result = play(
            click_plan((1.0, 1.0), 10.0, 2),
            || {
                let down = posted.borrow().last() == Some(&MouseKind::LeftDown);
                anyhow::ensure!(!down && posted.borrow().len() < 3, "stopped");
                Ok(())
            },
            |event| {
                posted.borrow_mut().push(event.kind);
                Ok(())
            },
        );
        assert!(result.is_err());
        use MouseKind::{LeftDown, LeftUp, Moved};
        assert_eq!(*posted.borrow(), [Moved, LeftDown, LeftUp]);
    }
}

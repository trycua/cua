// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS activation notifications and hardware activity for the shared
//! desktop policy. Event taps and AppKit observers own their native handles.

use cua_driver_core::desktop_state::DesktopMode;
use std::time::Duration;

use crate::apps;
use crate::focus_steal;
use cua_driver_core::desktop_state::SuppressionLease;

/// Protection stays on the same blocking worker as a synchronous action.
/// Dropping an unfinished guard releases both leases immediately.
#[derive(Default)]
pub(crate) struct FocusGuard {
    lease: Option<SuppressionLease>,
    key_focus: Option<crate::key_focus_guard::Lease>,
}

impl FocusGuard {
    fn arm(target: i32, prior: Option<i32>, origin: &'static str) -> Self {
        Self {
            lease: prior.and_then(|pid| {
                focus_steal::suppress(
                    Some(target),
                    None,
                    pid,
                    origin,
                    cua_driver_core::desktop_state::UndoWatch::arm(),
                    None,
                )
            }),
            key_focus: None,
        }
    }

    pub(crate) fn protect_with_windows(
        target: i32,
        prior: Option<i32>,
        origin: &'static str,
        windows: Option<&[crate::windows::WindowDescription]>,
    ) -> Self {
        if DesktopMode::foreground() || prior == Some(target) {
            return Self::default();
        }
        let mut guard = Self::arm(target, prior, origin);
        guard.key_focus = crate::key_focus_guard::protect_with_windows(target, windows);
        guard
    }

    pub(crate) fn finish(self) {
        if let Some(lease) = self.lease {
            lease.expire_after(Duration::from_millis(50));
        }
    }
}

/// Keep suppression alive through the asynchronous action.
pub async fn with_focus_suppressed<F, Fut, R>(
    target_pid: Option<i32>,
    prior_frontmost: Option<i32>,
    origin: &'static str,
    f: F,
) -> R
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = R>,
{
    with_focus_suppressed_with_windows(
        target_pid,
        prior_frontmost,
        origin,
        crate::windows::OnScreenWindows::default(),
        f,
    )
    .await
}

/// Like [`with_focus_suppressed`], reusing a request-scoped pre-action
/// on-screen window snapshot when checking initial stacking order.
pub(crate) async fn with_focus_suppressed_with_windows<F, Fut, R>(
    target_pid: Option<i32>,
    prior_frontmost: Option<i32>,
    origin: &'static str,
    windows: crate::windows::OnScreenWindows,
    f: F,
) -> R
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = R>,
{
    if DesktopMode::foreground() {
        return f().await;
    }
    let guard = match target_pid {
        Some(tp) if prior_frontmost != Some(tp) => {
            let mut guard = FocusGuard::arm(tp, prior_frontmost, origin);
            guard.key_focus = cua_driver_core::desktop_state::spawn_blocking(move || {
                crate::key_focus_guard::protect_with_windows(tp, windows.as_deref())
            })
            .await
            .ok()
            .flatten();
            guard
        }
        _ => FocusGuard::default(),
    };
    let result = f().await;
    guard.finish();
    result
}

/// Convenience wrapper that captures the current frontmost via
/// `apps::frontmost_pid()` at call time. Use when the caller doesn't
/// already have a `prior_frontmost` from a surrounding snapshot —
/// e.g. tools that only opt into the layer-3 guard without the
/// snapshot/detect cycle.
///
/// Most action tools should prefer `with_focus_suppressed` with an
/// explicit `prior_frontmost` captured *before* the snapshot, so the
/// wildcard lease + targeted lease both restore to the same pid.
pub async fn with_focus_suppressed_now<F, Fut, R>(
    target_pid: Option<i32>,
    origin: &'static str,
    f: F,
) -> R
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = R>,
{
    let prior = prior_front();
    with_focus_suppressed(target_pid, prior, origin, f).await
}

pub(crate) fn prior_front() -> Option<i32> {
    DesktopMode::prior(apps::frontmost_pid)
}

/// A hardware mouse-down or modifier change within this long before an
/// activation means the user may have caused it.
const USER_SWITCH_WINDOW_S: f64 = 1.0;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
    fn CGEventSourceButtonState(state: i32, button: u32) -> bool;
}

/// The event types that mean the user is working the mouse or keyboard:
/// button down and up (left, right, other), drags, key down and up, modifier
/// changes and scrolling. Pointer motion is read separately, with a shorter
/// threshold: a hand that has just moved the pointer is about to click or type,
/// but a pointer at rest on a trackpad is not a gesture to wait out.
const USER_INPUT_EVENTS: [u32; 13] = [1, 2, 3, 4, 6, 7, 10, 11, 12, 22, 25, 26, 27];

/// What the user is doing with the real hardware right now, for
/// [`cua_driver_core::user_activity`]: whether a mouse button is down, and how
/// long ago the last button, key, modifier or scroll event was.
///
/// Both readings come from the HID system state, which counts only events
/// that entered through the HID layer (the hardware). Events the driver posts
/// straight to a process (`SLEventPostToPid`, the route of every background
/// action) never enter it, so they are not mistaken for the user. A driver
/// action that posts at the HID tap (foreground delivery, a desktop-scope
/// click) is visible here; that errs toward waiting, never toward flashing.
pub fn user_activity() -> cua_driver_core::user_activity::Activity {
    const HID_SYSTEM_STATE: i32 = 1;
    let button_held =
        (0..3).any(|button| unsafe { CGEventSourceButtonState(HID_SYSTEM_STATE, button) });
    let since_last_input = USER_INPUT_EVENTS
        .into_iter()
        .map(|kind| unsafe { CGEventSourceSecondsSinceLastEventType(HID_SYSTEM_STATE, kind) })
        .filter(|since| since.is_finite() && *since >= 0.0)
        .min_by(f64::total_cmp)
        .map(std::time::Duration::from_secs_f64);
    let since_pointer_motion = {
        const MOUSE_MOVED: u32 = 5;
        let since =
            unsafe { CGEventSourceSecondsSinceLastEventType(HID_SYSTEM_STATE, MOUSE_MOVED) };
        (since.is_finite() && since >= 0.0).then(|| std::time::Duration::from_secs_f64(since))
    };
    cua_driver_core::user_activity::Activity {
        button_held,
        since_last_input,
        since_pointer_motion,
    }
}

/// Whether the user pressed a mouse button or a modifier key on the real
/// hardware just now. Events the driver posts to a pid do not count.
pub(crate) fn user_switched_recently() -> bool {
    const HID_SYSTEM_STATE: i32 = 1;
    const LEFT_MOUSE_DOWN: u32 = 1;
    const RIGHT_MOUSE_DOWN: u32 = 3;
    const FLAGS_CHANGED: u32 = 12;
    [LEFT_MOUSE_DOWN, RIGHT_MOUSE_DOWN, FLAGS_CHANGED]
        .into_iter()
        .any(|kind| {
            let since = unsafe { CGEventSourceSecondsSinceLastEventType(HID_SYSTEM_STATE, kind) };
            since.is_finite() && since < USER_SWITCH_WINDOW_S
        })
}

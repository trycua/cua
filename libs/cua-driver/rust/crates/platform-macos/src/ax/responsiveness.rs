// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Bounding accessibility requests and telling an application that stopped
//! answering them apart from one whose window cannot be resolved.
//!
//! An application answers accessibility requests on its main thread. When
//! that thread is blocked, every request waits out the messaging timeout and
//! fails with `kAXErrorCannotComplete`. A launching application and a process
//! with no accessibility server fail with the same error, but at once. The
//! wait is what tells them apart.

use super::bindings::{
    kAXErrorCannotComplete, kAXErrorSuccess, AXError, AXUIElementRef,
    AXUIElementSetMessagingTimeout, Ax,
};
use core_foundation::base::{CFIndex, TCFType};
use core_foundation::string::{CFString, CFStringRef};
use std::time::{Duration, Instant};

/// Per-request messaging timeout for every accessibility element this
/// process creates. Tokio cannot cancel a blocked `AXUIElementCopyAttributeValue`
/// after `spawn_blocking` starts, so this timeout is what keeps an
/// unresponsive application from holding a worker.
pub(crate) const AX_MESSAGING_TIMEOUT_SECONDS: f32 = 2.0;

/// Positive floor for `AXUIElementSetMessagingTimeout`. macOS treats `0.0` as
/// resetting the element back to the default messaging timeout (~6 s when no
/// process-wide default is set), so callers clamping to a remaining deadline
/// must never pass `0.0`.
pub(crate) const MIN_AX_MESSAGING_TIMEOUT_SECONDS: f32 = 0.05;

/// Shortest applied messaging timeout that can still prove an application's
/// main thread is unresponsive. Clamped tail slices below this threshold are
/// classified as plain timeouts instead of `AppUnresponsive`.
pub(crate) const MIN_UNRESPONSIVE_TIMEOUT_SECONDS: f32 = 0.5;

/// Fraction of the applied messaging timeout a failed `kAXErrorCannotComplete`
/// call must have waited to count as having waited out that timeout.
const UNRESPONSIVE_WAIT_FRACTION: f32 = 0.75;

/// How long a failed request must have waited to show the application stopped
/// answering, rather than refusing at once: most of the messaging timeout.
#[cfg(test)]
const UNRESPONSIVE_AFTER: Duration = Duration::from_millis(1_500);

/// Whether a failed accessibility IPC should stop the remaining setup or walk
/// immediately instead of cascading into additional IPCs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AxIpcStop {
    /// The IPC waited out a substantial timeout (`>= 0.5 s` applied), showing
    /// the target application stopped answering on its main thread.
    AppUnresponsive,
    /// The shared wall-clock deadline elapsed or a clamped tail IPC waited out
    /// its slice with `kAXErrorCannotComplete`.
    Timeout,
}

/// Compute the per-request AX messaging timeout bounded by `deadline` and
/// capped at `max_seconds`. Returns `None` once `now >= deadline`; otherwise
/// returns a value in `[MIN_AX_MESSAGING_TIMEOUT_SECONDS, ceiling]`.
pub(crate) fn clamped_timeout_seconds(
    deadline: Instant,
    now: Instant,
    max_seconds: f32,
) -> Option<f32> {
    let remaining = deadline.checked_duration_since(now)?;
    if remaining.is_zero() {
        return None;
    }
    let ceiling = max_seconds.max(MIN_AX_MESSAGING_TIMEOUT_SECONDS);
    Some(
        remaining
            .as_secs_f32()
            .clamp(MIN_AX_MESSAGING_TIMEOUT_SECONDS, ceiling),
    )
}

/// Set `element`'s AX messaging timeout to the remaining time before `deadline`,
/// clamped to `[MIN_AX_MESSAGING_TIMEOUT_SECONDS, max_seconds]`. Returns `None`
/// without updating the element once `Instant::now() >= deadline`.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef`.
pub(crate) unsafe fn clamp_messaging_timeout(
    element: AXUIElementRef,
    deadline: Instant,
    max_seconds: f32,
) -> Option<f32> {
    let applied = clamped_timeout_seconds(deadline, Instant::now(), max_seconds)?;
    AXUIElementSetMessagingTimeout(element, applied);
    Some(applied)
}

/// Apply either a deadline-clamped timeout or `max_seconds` (for node-only
/// walks with no wall-clock deadline). Returns `None` once `deadline` has
/// elapsed.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef`.
pub(crate) unsafe fn apply_messaging_timeout(
    element: AXUIElementRef,
    deadline: Option<Instant>,
    max_seconds: f32,
) -> Option<f32> {
    match deadline {
        Some(deadline) => clamp_messaging_timeout(element, deadline, max_seconds),
        None => {
            let applied = max_seconds.max(MIN_AX_MESSAGING_TIMEOUT_SECONDS);
            AXUIElementSetMessagingTimeout(element, applied);
            Some(applied)
        }
    }
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXUIElementCreateSystemWide() -> AXUIElementRef;
    fn AXUIElementGetAttributeValueCount(
        element: AXUIElementRef,
        attribute: CFStringRef,
        count: *mut CFIndex,
    ) -> AXError;
}

/// Target whose per-element AX messaging timeout can be updated or reset.
pub(crate) trait MessagingTimeout {
    fn set_messaging_timeout(&self, seconds: f32);
}

impl MessagingTimeout for Ax {
    fn set_messaging_timeout(&self, seconds: f32) {
        self.set_timeout(seconds);
    }
}

impl Ax {
    /// One optional read during an action's remaining observation budget.
    /// A late reply cannot shorten a wait or confirm an effect. Unlike the
    /// tree walker these short probes have no minimum time slice.
    pub(crate) fn read_until<T>(
        &self,
        deadline: Instant,
        read: impl FnOnce(AXUIElementRef) -> Option<T>,
    ) -> Option<T> {
        let left = deadline.checked_duration_since(Instant::now())?;
        // Setting a zero timeout would restore the system default.
        if left.is_zero()
            || unsafe { AXUIElementSetMessagingTimeout(**self, left.as_secs_f32()) }
                != kAXErrorSuccess
        {
            return None;
        }
        let _reset = ElementTimeoutReset::new(self);
        let value = read(**self)?;
        (Instant::now() < deadline).then_some(value)
    }
}

/// Restores an element's AX messaging timeout to `0.0` on drop so a clamped
/// per-element timeout never leaks onto a handle retained past this scope.
/// When [`install_default_messaging_timeout`] has run, `0.0` restores the
/// process-wide [`AX_MESSAGING_TIMEOUT_SECONDS`] default.
pub(crate) struct ElementTimeoutReset<'a, T: MessagingTimeout = Ax>(&'a T);

impl<'a, T: MessagingTimeout> ElementTimeoutReset<'a, T> {
    pub(crate) fn new(element: &'a T) -> Self {
        Self(element)
    }
}

impl<T: MessagingTimeout> Drop for ElementTimeoutReset<'_, T> {
    fn drop(&mut self) {
        self.0.set_messaging_timeout(0.0);
    }
}

/// Raw-pointer counterpart to [`ElementTimeoutReset`] for `unsafe fn` helpers
/// operating on a borrowed `AXUIElementRef`.
pub(crate) struct RawTimeoutReset(AXUIElementRef);

impl RawTimeoutReset {
    /// # Safety
    ///
    /// `element` must remain a valid, live `AXUIElementRef` until the returned
    /// guard is dropped.
    pub(crate) unsafe fn new(element: AXUIElementRef) -> Self {
        Self(element)
    }
}

impl Drop for RawTimeoutReset {
    fn drop(&mut self) {
        unsafe {
            let _ = AXUIElementSetMessagingTimeout(self.0, 0.0);
        }
    }
}

/// Set [`AX_MESSAGING_TIMEOUT_SECONDS`] as this process's default for every
/// accessibility element, including those created by code that never sets
/// one. Without it a request to a blocked application waits the system
/// default of about six seconds. Idempotent.
pub fn install_default_messaging_timeout() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| unsafe {
        // Setting the timeout on the system-wide element sets the global
        // timeout for every element of this process.
        if let Some(system_wide) = Ax::adopt(AXUIElementCreateSystemWide()) {
            system_wide.set_timeout(AX_MESSAGING_TIMEOUT_SECONDS);
        }
    });
}

/// Whether one failed request shows the application stopped answering, scaled
/// to `applied_timeout_s`. Short clamped tail slices (below `0.5 s`) return
/// `false` so exhausting the walk budget near the deadline is reported as a
/// plain timeout rather than `AppUnresponsive`.
pub(crate) fn waited_out_timeout_for(
    error: AXError,
    waited: Duration,
    applied_timeout_s: f32,
) -> bool {
    if error != kAXErrorCannotComplete
        || !applied_timeout_s.is_finite()
        || applied_timeout_s < MIN_UNRESPONSIVE_TIMEOUT_SECONDS
    {
        return false;
    }
    waited >= Duration::from_secs_f32(applied_timeout_s * UNRESPONSIVE_WAIT_FRACTION)
}

/// Whether one failed request shows the application stopped answering: it
/// failed with `kAXErrorCannotComplete` after waiting out most of the
/// default messaging timeout.
pub(crate) fn waited_out_timeout(error: AXError, waited: Duration) -> bool {
    waited_out_timeout_for(error, waited, AX_MESSAGING_TIMEOUT_SECONDS)
}

/// Classify a failed AX IPC given its error code, observed wait duration,
/// applied messaging timeout, and optional shared deadline.
pub(crate) fn classify_ipc_error(
    error: AXError,
    waited: Duration,
    applied_timeout_s: f32,
    deadline: Option<Instant>,
    now: Instant,
) -> Option<AxIpcStop> {
    if waited_out_timeout_for(error, waited, applied_timeout_s) {
        return Some(AxIpcStop::AppUnresponsive);
    }
    if deadline.is_some_and(|d| now >= d) {
        return Some(AxIpcStop::Timeout);
    }
    if error == kAXErrorCannotComplete
        && applied_timeout_s.is_finite()
        && (MIN_AX_MESSAGING_TIMEOUT_SECONDS..MIN_UNRESPONSIVE_TIMEOUT_SECONDS)
            .contains(&applied_timeout_s)
        && waited >= Duration::from_secs_f32(applied_timeout_s * UNRESPONSIVE_WAIT_FRACTION)
    {
        return Some(AxIpcStop::Timeout);
    }
    None
}

/// Ask the application element one cheap question (the size of its window
/// list) and report whether it stopped answering. Costs one round trip when
/// the application is healthy and at most one messaging timeout when not.
///
/// # Safety
///
/// `app` must be a valid application element whose messaging timeout is
/// [`AX_MESSAGING_TIMEOUT_SECONDS`].
pub(crate) unsafe fn app_unresponsive(app: AXUIElementRef) -> bool {
    let _ = AXUIElementSetMessagingTimeout(app, AX_MESSAGING_TIMEOUT_SECONDS);
    let attribute = CFString::from_static_string("AXWindows");
    let mut count: CFIndex = 0;
    let started = Instant::now();
    let error = AXUIElementGetAttributeValueCount(app, attribute.as_concrete_TypeRef(), &mut count);
    error != kAXErrorSuccess && waited_out_timeout(error, started.elapsed())
}

/// [`app_unresponsive`] for `pid`. Ensures the process-wide 2 s messaging
/// timeout is installed so direct callers that bypass `registry::register_all`
/// do not inherit the system's 6 s default.
pub fn pid_unresponsive(pid: i32) -> bool {
    install_default_messaging_timeout();
    Ax::app(pid).is_some_and(|app| unsafe { app_unresponsive(*app) })
}

/// The plain-language cause shown when an application stopped answering.
pub(crate) fn unresponsive_reason(pid: i32) -> String {
    format!(
        "app_unresponsive: pid {pid} is not answering accessibility requests (each one waited \
         out the {AX_MESSAGING_TIMEOUT_SECONDS} s timeout). Its main thread is busy or blocked, \
         so no read or input can reach it until it recovers. Wait and retry; if it stays \
         frozen, the app itself needs attention (for example, quit and reopen it)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ax::bindings::{kAXErrorAPIDisabled, kAXErrorFailure};

    #[test]
    fn only_a_timed_out_cannot_complete_is_unresponsive() {
        let long = Duration::from_millis(1_900);
        assert!(waited_out_timeout(kAXErrorCannotComplete, long));
        // A launching app or a process with no AX server refuses at once.
        assert!(!waited_out_timeout(
            kAXErrorCannotComplete,
            Duration::from_millis(3)
        ));
        // Other errors are not a blocked main thread, however long they took.
        assert!(!waited_out_timeout(kAXErrorFailure, long));
        assert!(!waited_out_timeout(kAXErrorAPIDisabled, long));
    }

    #[test]
    fn the_threshold_sits_inside_the_messaging_timeout() {
        let timeout = Duration::from_secs_f32(AX_MESSAGING_TIMEOUT_SECONDS);
        assert!(UNRESPONSIVE_AFTER < timeout);
        assert!(UNRESPONSIVE_AFTER >= timeout / 2);
    }

    #[test]
    fn the_reason_names_the_code_and_the_remedy() {
        let reason = unresponsive_reason(42);
        assert!(reason.starts_with("app_unresponsive:"));
        assert!(reason.contains("pid 42"));
        assert!(!reason.contains("Space"), "{reason}");
        assert!(!reason.contains("foreground"), "{reason}");
    }

    #[test]
    fn clamp_messaging_timeout_never_passes_zero_and_stops_at_deadline() {
        let now = Instant::now();
        // At or past the deadline: stop without scheduling another IPC.
        assert_eq!(
            clamped_timeout_seconds(now, now, AX_MESSAGING_TIMEOUT_SECONDS),
            None
        );
        assert_eq!(
            clamped_timeout_seconds(
                now.checked_sub(Duration::from_millis(1)).unwrap_or(now),
                now,
                AX_MESSAGING_TIMEOUT_SECONDS
            ),
            None
        );
        // Tiny positive remaining durations clamp up to the positive floor, never 0.0.
        for tiny in [
            Duration::from_nanos(1),
            Duration::from_millis(1),
            Duration::from_millis(49),
        ] {
            let applied = clamped_timeout_seconds(now + tiny, now, AX_MESSAGING_TIMEOUT_SECONDS)
                .expect("positive remaining time yields a clamped timeout");
            assert!(
                applied > 0.0,
                "must never pass 0.0 to AXUIElementSetMessagingTimeout"
            );
            assert_eq!(applied, MIN_AX_MESSAGING_TIMEOUT_SECONDS);
        }
        // Remaining time inside the bounds is preserved.
        let mid = clamped_timeout_seconds(
            now + Duration::from_millis(400),
            now,
            AX_MESSAGING_TIMEOUT_SECONDS,
        )
        .unwrap();
        assert!((mid - 0.4).abs() < 1e-4, "got {mid}");
        // Remaining time above the ceiling is capped at AX_MESSAGING_TIMEOUT_SECONDS.
        assert_eq!(
            clamped_timeout_seconds(
                now + Duration::from_secs(10),
                now,
                AX_MESSAGING_TIMEOUT_SECONDS
            ),
            Some(AX_MESSAGING_TIMEOUT_SECONDS)
        );
        // Ceiling below the floor still stays at the positive floor.
        assert_eq!(
            clamped_timeout_seconds(now + Duration::from_secs(1), now, 0.0),
            Some(MIN_AX_MESSAGING_TIMEOUT_SECONDS)
        );
    }

    #[test]
    fn waited_out_timeout_for_distinguishes_clamped_tail_from_unresponsive() {
        let now = Instant::now();
        // A 100 ms clamped tail is below 0.5 s, so it is a plain Timeout, not AppUnresponsive.
        assert!(!waited_out_timeout_for(
            kAXErrorCannotComplete,
            Duration::from_millis(100),
            0.1,
        ));
        assert_eq!(
            classify_ipc_error(
                kAXErrorCannotComplete,
                Duration::from_millis(100),
                0.1,
                Some(now),
                now,
            ),
            Some(AxIpcStop::Timeout)
        );
        // Even if the kernel wakes a few ms before the deadline, waiting out the
        // clamped 100 ms slice classifies as Timeout rather than cascading.
        assert_eq!(
            classify_ipc_error(
                kAXErrorCannotComplete,
                Duration::from_millis(90),
                0.1,
                Some(now + Duration::from_millis(10)),
                now,
            ),
            Some(AxIpcStop::Timeout)
        );
        // A full 2.0 s wait (>= 1.5 s) or 1.0 s wait (>= 0.75 s) is AppUnresponsive.
        assert!(waited_out_timeout_for(
            kAXErrorCannotComplete,
            Duration::from_millis(1_500),
            AX_MESSAGING_TIMEOUT_SECONDS,
        ));
        assert!(waited_out_timeout_for(
            kAXErrorCannotComplete,
            Duration::from_millis(800),
            1.0,
        ));
        assert_eq!(
            classify_ipc_error(
                kAXErrorCannotComplete,
                Duration::from_millis(1_500),
                AX_MESSAGING_TIMEOUT_SECONDS,
                Some(now),
                now,
            ),
            Some(AxIpcStop::AppUnresponsive)
        );
        // A fast refusal before the deadline is neither unresponsive nor a timeout.
        assert_eq!(
            classify_ipc_error(
                kAXErrorCannotComplete,
                Duration::from_millis(3),
                0.1,
                Some(now + Duration::from_millis(97)),
                now,
            ),
            None
        );
    }
}

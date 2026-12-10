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
    kAXErrorCannotComplete, kAXErrorSuccess, AXError, AXUIElementCreateApplication, AXUIElementRef,
    AXUIElementSetMessagingTimeout,
};
use core_foundation::base::{CFIndex, CFRelease, CFTypeRef, TCFType};
use core_foundation::string::{CFString, CFStringRef};
use std::time::{Duration, Instant};

/// Per-request messaging timeout for every accessibility element this
/// process creates. Tokio cannot cancel a blocked `AXUIElementCopyAttributeValue`
/// after `spawn_blocking` starts, so this timeout is what keeps an
/// unresponsive application from holding a worker.
pub(crate) const AX_MESSAGING_TIMEOUT_SECONDS: f32 = 2.0;

/// How long a failed request must have waited to show the application stopped
/// answering, rather than refusing at once: most of the messaging timeout.
const UNRESPONSIVE_AFTER: Duration = Duration::from_millis(1_500);

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXUIElementCreateSystemWide() -> AXUIElementRef;
    fn AXUIElementGetAttributeValueCount(
        element: AXUIElementRef,
        attribute: CFStringRef,
        count: *mut CFIndex,
    ) -> AXError;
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
        let system_wide = AXUIElementCreateSystemWide();
        if !system_wide.is_null() {
            let _ = AXUIElementSetMessagingTimeout(system_wide, AX_MESSAGING_TIMEOUT_SECONDS);
            CFRelease(system_wide as CFTypeRef);
        }
    });
}

/// Whether one failed request shows the application stopped answering: it
/// failed with `kAXErrorCannotComplete` after waiting out most of the
/// messaging timeout.
pub(crate) fn waited_out_timeout(error: AXError, waited: Duration) -> bool {
    error == kAXErrorCannotComplete && waited >= UNRESPONSIVE_AFTER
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
/// timeout is installed so direct callers that bypass `tools::register_all`
/// do not inherit the system's 6 s default.
pub fn pid_unresponsive(pid: i32) -> bool {
    install_default_messaging_timeout();
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return false;
        }
        let unresponsive = app_unresponsive(app);
        CFRelease(app as CFTypeRef);
        unresponsive
    }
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
}

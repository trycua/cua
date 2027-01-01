// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS LocalAuthentication confirmation for live authorization grants.
//!
//! `LAContext` renders its Touch ID / password sheet inside `coreautha`
//! (`com.apple.LocalAuthentication.UIAgent`), which is already blocked from
//! synthetic approval in `cua_driver_core::security_prompt`. When local
//! authentication is unavailable (headless SSH, CI, or a VM without a login
//! passcode), callers fall back to the daemon's single-use TTY challenge.

use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use block2::RcBlock;
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{AnyClass, Bool};
use objc2::{msg_send, msg_send_id};
use objc2_foundation::{NSError, NSObject, NSString};

#[link(name = "LocalAuthentication", kind = "framework")]
extern "C" {}

/// `LAErrorDomain` identifier exported by `LocalAuthentication.framework`.
const LA_ERROR_DOMAIN: &str = "com.apple.LocalAuthentication";

/// `LAPolicyDeviceOwnerAuthentication` (biometrics, Apple Watch, or login password).
const LA_POLICY_DEVICE_OWNER_AUTHENTICATION: isize = 2;

/// `LAErrorPasscodeNotSet`
const LA_ERROR_PASSCODE_NOT_SET: isize = -5;
/// `LAErrorBiometryNotAvailable` (and legacy `LAErrorTouchIDNotAvailable`)
const LA_ERROR_BIOMETRY_NOT_AVAILABLE: isize = -6;
/// `LAErrorBiometryNotEnrolled` (and legacy `LAErrorTouchIDNotEnrolled`)
const LA_ERROR_BIOMETRY_NOT_ENROLLED: isize = -7;
/// `LAErrorNotInteractive`
const LA_ERROR_NOT_INTERACTIVE: isize = -1004;

/// Result of probing whether macOS `LocalAuthentication` can evaluate
/// device-owner authentication right now without displaying UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalAuthAvailability {
    Available,
    Unavailable(String),
    Denied(String),
}

/// Result of attempting macOS `LocalAuthentication` confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalAuthOutcome {
    Approved,
    Denied(String),
    Unavailable(String),
}

struct ContextGuard(Retained<NSObject>);

impl Drop for ContextGuard {
    fn drop(&mut self) {
        unsafe {
            let _: () = msg_send![&*self.0, invalidate];
        }
    }
}

fn new_context() -> Result<ContextGuard, String> {
    let class = AnyClass::get("LAContext")
        .ok_or_else(|| "LocalAuthentication framework is unavailable".to_owned())?;
    let context: Option<Retained<NSObject>> = unsafe { msg_send_id![class, new] };
    context
        .map(ContextGuard)
        .ok_or_else(|| "failed to allocate LAContext".to_owned())
}

fn describe_error(err: *mut NSError, fallback: &str) -> (String, isize, String) {
    if err.is_null() {
        return (String::new(), 0, fallback.to_owned());
    }
    unsafe {
        let err_ref = &*err;
        (
            err_ref.domain().to_string(),
            err_ref.code(),
            err_ref.localizedDescription().to_string(),
        )
    }
}

fn is_unavailable_error(domain: &str, code: isize) -> bool {
    domain == LA_ERROR_DOMAIN
        && matches!(
            code,
            LA_ERROR_PASSCODE_NOT_SET
                | LA_ERROR_BIOMETRY_NOT_AVAILABLE
                | LA_ERROR_BIOMETRY_NOT_ENROLLED
                | LA_ERROR_NOT_INTERACTIVE
        )
}

fn classify_error(domain: &str, code: isize, message: String) -> LocalAuthOutcome {
    if is_unavailable_error(domain, code) {
        LocalAuthOutcome::Unavailable(message)
    } else {
        LocalAuthOutcome::Denied(message)
    }
}

fn classify_availability(domain: &str, code: isize, message: String) -> LocalAuthAvailability {
    if is_unavailable_error(domain, code) {
        LocalAuthAvailability::Unavailable(message)
    } else {
        LocalAuthAvailability::Denied(message)
    }
}

/// Check whether `LAContext` can evaluate device-owner authentication right now
/// without displaying any UI.
pub fn can_authenticate() -> LocalAuthAvailability {
    autoreleasepool(|_| {
        let context = match new_context() {
            Ok(context) => context,
            Err(message) => return LocalAuthAvailability::Unavailable(message),
        };
        let mut error: *mut NSError = std::ptr::null_mut();
        let can_eval: Bool = unsafe {
            msg_send![
                &*context.0,
                canEvaluatePolicy: LA_POLICY_DEVICE_OWNER_AUTHENTICATION,
                error: &mut error
            ]
        };
        if can_eval.as_bool() {
            LocalAuthAvailability::Available
        } else {
            let (domain, code, message) =
                describe_error(error, "device owner authentication is unavailable");
            classify_availability(&domain, code, message)
        }
    })
}

/// Prompt the device owner via macOS `LocalAuthentication` (`coreautha`).
///
/// Must be called from a blocking worker thread (never directly on an async
/// executor worker thread).
pub fn evaluate(reason: &str, timeout: Duration) -> LocalAuthOutcome {
    autoreleasepool(|_| {
        let context = match new_context() {
            Ok(context) => context,
            Err(message) => return LocalAuthOutcome::Unavailable(message),
        };
        let mut error: *mut NSError = std::ptr::null_mut();
        let can_eval: Bool = unsafe {
            msg_send![
                &*context.0,
                canEvaluatePolicy: LA_POLICY_DEVICE_OWNER_AUTHENTICATION,
                error: &mut error
            ]
        };
        if !can_eval.as_bool() {
            let (domain, code, message) =
                describe_error(error, "device owner authentication is unavailable");
            return classify_error(&domain, code, message);
        }

        let (tx, rx) = mpsc::sync_channel::<LocalAuthOutcome>(1);
        let sender = Arc::new(Mutex::new(Some(tx)));
        let block = RcBlock::new(move |success: Bool, err: *mut NSError| {
            let outcome = if success.as_bool() {
                LocalAuthOutcome::Approved
            } else {
                let (domain, code, message) =
                    describe_error(err, "authentication was not approved");
                classify_error(&domain, code, message)
            };
            if let Some(tx) = sender.lock().ok().and_then(|mut guard| guard.take()) {
                let _ = tx.try_send(outcome);
            }
        });

        let reason_ns = NSString::from_str(reason);
        unsafe {
            let _: () = msg_send![
                &*context.0,
                evaluatePolicy: LA_POLICY_DEVICE_OWNER_AUTHENTICATION,
                localizedReason: &*reason_ns,
                reply: &*block
            ];
        }

        match rx.recv_timeout(timeout) {
            Ok(outcome) => outcome,
            Err(RecvTimeoutError::Timeout) => {
                // `ContextGuard::drop` invalidates the context and dismisses the prompt.
                LocalAuthOutcome::Denied("macOS authentication prompt timed out".to_owned())
            }
            Err(RecvTimeoutError::Disconnected) => {
                LocalAuthOutcome::Denied("macOS authentication prompt disconnected".to_owned())
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn la_error_domain_unavailability_codes_map_to_unavailable_others_deny() {
        for (code, msg) in [
            (LA_ERROR_PASSCODE_NOT_SET, "no passcode"),
            (LA_ERROR_BIOMETRY_NOT_AVAILABLE, "no biometry"),
            (LA_ERROR_BIOMETRY_NOT_ENROLLED, "not enrolled"),
            (LA_ERROR_NOT_INTERACTIVE, "not interactive"),
        ] {
            assert_eq!(
                classify_error(LA_ERROR_DOMAIN, code, msg.into()),
                LocalAuthOutcome::Unavailable(msg.into())
            );
            assert_eq!(
                classify_availability(LA_ERROR_DOMAIN, code, msg.into()),
                LocalAuthAvailability::Unavailable(msg.into())
            );
        }

        for (code, msg) in [
            (-1, "failed"),
            (-2, "cancelled"),
            (-4, "system cancel"),
            (-8, "biometry lockout"),
            (-9, "app cancel"),
            (-10, "invalid context"),
            (-999, "unknown"),
            (0, "zero"),
        ] {
            assert_eq!(
                classify_error(LA_ERROR_DOMAIN, code, msg.into()),
                LocalAuthOutcome::Denied(msg.into())
            );
            assert_eq!(
                classify_availability(LA_ERROR_DOMAIN, code, msg.into()),
                LocalAuthAvailability::Denied(msg.into())
            );
        }
    }

    #[test]
    fn non_la_error_domain_always_maps_to_denied_even_for_matching_codes() {
        for domain in [
            "",
            "NSCocoaErrorDomain",
            "NSPOSIXErrorDomain",
            "com.apple.LocalAuthentication.extra",
            "com.example.Fake",
        ] {
            for code in [
                LA_ERROR_PASSCODE_NOT_SET,
                LA_ERROR_BIOMETRY_NOT_AVAILABLE,
                LA_ERROR_BIOMETRY_NOT_ENROLLED,
                LA_ERROR_NOT_INTERACTIVE,
                -2,
                0,
            ] {
                assert_eq!(
                    classify_error(domain, code, "other domain".into()),
                    LocalAuthOutcome::Denied("other domain".into()),
                    "domain={domain:?} code={code}"
                );
                assert_eq!(
                    classify_availability(domain, code, "other domain".into()),
                    LocalAuthAvailability::Denied("other domain".into()),
                    "domain={domain:?} code={code}"
                );
            }
        }
    }

    #[test]
    fn null_nserror_fails_closed_as_denied() {
        let (domain, code, message) = describe_error(std::ptr::null_mut(), "missing error");
        assert!(domain.is_empty());
        assert_eq!(code, 0);
        assert_eq!(
            classify_error(&domain, code, message.clone()),
            LocalAuthOutcome::Denied("missing error".into())
        );
        assert_eq!(
            classify_availability(&domain, code, message),
            LocalAuthAvailability::Denied("missing error".into())
        );
    }

    #[test]
    fn can_authenticate_does_not_prompt_or_panic() {
        // Result depends on host login session / passcode state; simply verify
        // the LocalAuthentication framework links and responds cleanly without UI.
        let _ = can_authenticate();
    }
}

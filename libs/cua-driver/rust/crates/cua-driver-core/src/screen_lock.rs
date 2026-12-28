// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a session's lock state admits: input and capture admission, the
//! refusals a caller reads, and the guard that refuses at tool entry. An
//! adapter only reports a [`LockState`].

use crate::{
    background_input::refusal_codes,
    os_backend::{Refusal, RefusalCode},
};
use serde_json::Value;

pub(crate) const SCREEN_LOCKED_CODE: &str = refusal_codes::SCREEN_LOCKED;
const LOCK_UNKNOWN_PREFIX: &str = "foreground_unavailable: the lock state is unknown";

/// Typed error returned when an operation is refused because the Linux session
/// screen is locked or its screensaver is active.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{SCREEN_LOCKED_CODE}: {message}")]
pub struct ScreenLocked {
    pub message: String,
}

/// Result of probing the session's screen-lock state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LockState {
    /// A matching screensaver or `logind` session reports the screen locked.
    Locked(String),
    /// A matching lock source reported unlocked and none reported locked or
    /// failed.
    Unlocked,
    /// No lock source applies to this session (e.g. headless `Xvfb`, a
    /// container without a screensaver or `logind`, or a compositor that
    /// exposes no lock state).
    Unavailable(String),
    /// A matching lock source is present (or a live bus/probe failed or timed
    /// out), so the session could not be confirmed unlocked.
    Unknown(String),
}

/// What an operation addresses when evaluated against [`LockState`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LockScope {
    WindowInput,
    /// Window input whose route addresses or activates the target itself,
    /// without the shared foreground transaction's focus read-back (including
    /// background AT-SPI, MPX, XSendEvent, and `LeaveFocused` foreground runs).
    #[default]
    TargetBoundInput,
    DesktopInput,
    Capture,
}

impl LockScope {
    /// Only the host can opt into direct desktop input. A delivery mode
    /// supplied by a tool cannot relax this rule or authorize a capture.
    pub fn needs_probe(self) -> bool {
        self == Self::Capture || !crate::desktop_state::DesktopMode::foreground()
    }
}

/// Decide whether `locked` admits an operation of `scope`.
///
/// - [`LockState::Locked`] refuses every scope with `screen_locked:`.
/// - [`LockState::Unlocked`] admits every scope.
/// - [`LockState::Unknown`] (a live lock source is present or the probe failed
///   or timed out) refuses every input scope — even when `focused == Some(true)`
///   — because X11 focus read-back cannot rule out a lock-screen grab.
/// - [`LockState::Unavailable`] (no lock source applies, such as headless
///   `Xvfb` or compositors without lock reporting) admits `TargetBoundInput`,
///   `DesktopInput`, and `Capture`, and admits `WindowInput` only when the
///   target's exact focus was read back as `Some(true)`.
pub fn admit(scope: LockScope, locked: &LockState, focused: Option<bool>) -> anyhow::Result<()> {
    match (locked, scope) {
        (LockState::Locked(why), LockScope::Capture) => Err(ScreenLocked {
            message: format!(
                "{why}; windows may not be painted while the screen is locked, \
                 so no screenshot was captured"
            ),
        }
        .into()),
        (LockState::Locked(why), _) => Err(ScreenLocked {
            message: format!("{why}, so nothing was sent or captured"),
        }
        .into()),
        (LockState::Unlocked, _) | (LockState::Unknown(_), LockScope::Capture) => Ok(()),
        (LockState::Unknown(why), _) => {
            anyhow::bail!("{LOCK_UNKNOWN_PREFIX} ({why}); nothing was sent")
        }
        (
            LockState::Unavailable(_),
            LockScope::TargetBoundInput | LockScope::DesktopInput | LockScope::Capture,
        ) => Ok(()),
        (LockState::Unavailable(_), LockScope::WindowInput) if focused == Some(true) => Ok(()),
        (LockState::Unavailable(why), LockScope::WindowInput) => {
            anyhow::bail!("{LOCK_UNKNOWN_PREFIX} ({why}) and the target's focus was not read back")
        }
    }
}

/// Pick the entry-guard [`LockScope`] for a tool call's arguments.
pub fn scope_for_args(args: &Value) -> LockScope {
    let desktop = args.get("scope").and_then(Value::as_str) == Some("desktop")
        || args.pointer("/target/kind").and_then(Value::as_str) == Some("desktop")
        || (args.get("coordinate_frame").and_then(Value::as_str) == Some("desktop")
            && args.get("pid").is_none());
    if desktop {
        LockScope::DesktopInput
    } else {
        LockScope::TargetBoundInput
    }
}

fn is_screen_locked_message(text: &str) -> bool {
    text.strip_prefix(SCREEN_LOCKED_CODE)
        .is_some_and(|rest| rest.starts_with(':'))
}

/// Whether `error` carries a [`ScreenLocked`] refusal (either anywhere in its
/// cause chain or via the stable `screen_locked:` prefix).
pub fn is_screen_locked_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<ScreenLocked>())
        || is_screen_locked_message(&error.to_string())
}

/// Run `capture` only when `probe` does not report the session screen locked.
///
/// Admits [`LockState::Unlocked`], [`LockState::Unavailable`] (headless
/// `Xvfb`, containers without D-Bus or `logind`, or compositors that expose no
/// lock state), and [`LockState::Unknown`] (transient probe failures), so
/// screenshots are refused only when the session is provably locked or its
/// screensaver is active.
pub fn capture_if_unlocked<T>(
    probe: impl FnOnce() -> LockState,
    capture: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    admit(LockScope::Capture, &probe(), None)?;
    capture()
}

/// Run `primary`, falling back to `fallback` only when `primary` fails for a
/// reason other than a locked screen.
pub fn capture_with_lock_preserving_fallback<T>(
    primary: impl FnOnce() -> anyhow::Result<T>,
    fallback: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    match primary() {
        Ok(value) => Ok(value),
        Err(error) if is_screen_locked_error(&error) => Err(error),
        Err(_) => fallback(),
    }
}

/// The refusal a lock-refusal error string stands for, or `None` if `text` is
/// not one.
pub fn refusal_from_message(text: &str) -> Option<Refusal> {
    let code = if is_screen_locked_message(text) {
        RefusalCode::ScreenLocked
    } else if text.starts_with(LOCK_UNKNOWN_PREFIX) {
        RefusalCode::ForegroundUnavailable
    } else {
        return None;
    };
    let detail = text.split_once(": ").map_or(text, |(_, detail)| detail);
    Some(Refusal::new(code, detail.to_owned()))
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn admit_enforces_locked_unknown_and_unavailable_rules() {
        let locked = LockState::Locked("screensaver active".into());
        let unknown = LockState::Unknown("probe timed out".into());
        let unavailable = LockState::Unavailable("no source".into());

        for scope in [
            LockScope::WindowInput,
            LockScope::TargetBoundInput,
            LockScope::DesktopInput,
            LockScope::Capture,
        ] {
            let err = admit(scope, &locked, Some(true)).unwrap_err().to_string();
            assert!(err.starts_with("screen_locked:"), "{err}");
            admit(scope, &LockState::Unlocked, Some(false)).unwrap();
        }

        // Unknown (owned lock source failed/timed out) refuses every input scope,
        // even when X11 focus was read back as true.
        for scope in [
            LockScope::WindowInput,
            LockScope::TargetBoundInput,
            LockScope::DesktopInput,
        ] {
            let err = admit(scope, &unknown, Some(true)).unwrap_err().to_string();
            assert!(
                err.starts_with("foreground_unavailable: the lock state is unknown"),
                "{scope:?}: {err}"
            );
        }
        admit(LockScope::Capture, &unknown, None).unwrap();

        // Unavailable (headless / unsupported compositor) keeps legacy rules.
        admit(LockScope::WindowInput, &unavailable, Some(true)).unwrap();
        assert_eq!(
            admit(LockScope::WindowInput, &unavailable, Some(false))
                .unwrap_err()
                .to_string(),
            "foreground_unavailable: the lock state is unknown (no source) and the target's focus was not read back"
        );
        assert!(admit(LockScope::WindowInput, &unavailable, None).is_err());
        admit(LockScope::TargetBoundInput, &unavailable, None).unwrap();
        admit(LockScope::DesktopInput, &unavailable, None).unwrap();
        admit(LockScope::Capture, &unavailable, None).unwrap();
    }

    #[test]
    fn scope_for_args_classifies_desktop_and_window_calls() {
        assert_eq!(
            scope_for_args(&json!({"scope": "desktop"})),
            LockScope::DesktopInput
        );
        assert_eq!(
            scope_for_args(&json!({"target": {"kind": "desktop"}})),
            LockScope::DesktopInput
        );
        assert_eq!(
            scope_for_args(&json!({"coordinate_frame": "desktop"})),
            LockScope::DesktopInput
        );
        assert_eq!(
            scope_for_args(&json!({"coordinate_frame": "desktop", "pid": 42})),
            LockScope::TargetBoundInput
        );
        assert_eq!(
            scope_for_args(&json!({"pid": 42, "window_id": 7})),
            LockScope::TargetBoundInput
        );
    }

    #[test]
    fn refusal_from_message_matches_only_lock_refusals() {
        let locked = refusal_from_message("screen_locked: active").unwrap();
        let structured = locked.fields();
        assert_eq!(structured["code"], "screen_locked");
        assert_eq!(structured["effect"], "refused");

        let unknown =
            refusal_from_message("foreground_unavailable: the lock state is unknown (timeout)")
                .unwrap();
        assert_eq!(unknown.code(), "foreground_unavailable");

        assert!(refusal_from_message("screen_locked_other: nope").is_none());
        assert!(refusal_from_message("foreground_unavailable: window lost focus").is_none());
    }
    #[test]
    fn capture_fallback_stops_on_screen_locked_and_retries_other_errors() {
        use std::cell::Cell;

        let fallback_calls = Cell::new(0usize);
        let locked = admit(
            LockScope::Capture,
            &LockState::Locked("org.gnome.ScreenSaver active".into()),
            None,
        )
        .unwrap_err();
        let err = capture_with_lock_preserving_fallback(
            || Err::<&str, _>(locked),
            || {
                fallback_calls.set(fallback_calls.get() + 1);
                Ok("fallback-frame")
            },
        )
        .unwrap_err();
        assert_eq!(fallback_calls.get(), 0, "must not fall back when locked");
        assert!(is_screen_locked_error(&err));

        let recovered = capture_with_lock_preserving_fallback(
            || Err::<&str, _>(anyhow::anyhow!("window rectangle lies outside screen")),
            || {
                fallback_calls.set(fallback_calls.get() + 1);
                Ok("fallback-frame")
            },
        )
        .unwrap();
        assert_eq!(recovered, "fallback-frame");
        assert_eq!(fallback_calls.get(), 1);
    }
}

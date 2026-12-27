// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Per-call input delivery mode. Every platform accepts the same two
//! `delivery_mode` rungs, parsed the same way.

use serde_json::Value;

/// Input delivery modality: the agent-selected rung of the
/// best-effort-background ladder, passed per call (never a stored or
/// configured setting).
///
/// - `BackgroundPreferred` (default, `delivery_mode` omitted): inject without
///   activating or raising the target. When the platform cannot do that, the
///   tool refuses with [`crate::os_backend::Refusal::background`] instead of fronting,
///   unless the operator allowed a brief foreground step or `run_steps` was
///   given `foreground_fallback`.
/// - `BackgroundStrict` (explicit `"background"`): the same injection, and the
///   call opts out of every escalation: no brief foreground step and no
///   `run_steps` foreground fallback.
/// - `Foreground`: activate the target for the action. This is the agent's
///   explicit last resort.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
pub enum DeliveryMode {
    #[default]
    BackgroundPreferred,
    BackgroundStrict,
    Foreground,
}

impl DeliveryMode {
    /// Parse the per-call `delivery_mode` argument. Only an explicit
    /// case-insensitive `"foreground"` fronts. An explicit `"background"` is
    /// strict; anything else, omitted, garbage or a removed legacy value
    /// (`"auto"`), is preferred background, so it never silently fronts.
    pub fn parse(arg: Option<&str>) -> Self {
        match arg {
            Some(s) if s.eq_ignore_ascii_case("foreground") => Self::Foreground,
            Some(s) if s.eq_ignore_ascii_case("background") => Self::BackgroundStrict,
            _ => Self::BackgroundPreferred,
        }
    }

    /// Parse from a tool's JSON args, reading the `delivery_mode` field.
    pub fn from_args(args: &Value) -> Self {
        Self::parse(args.get("delivery_mode").and_then(Value::as_str))
    }

    pub fn is_foreground(self) -> bool {
        matches!(self, Self::Foreground)
    }

    /// The mode as calls spell it.
    pub fn label(self) -> &'static str {
        if self.is_foreground() {
            "foreground"
        } else {
            "background"
        }
    }

    pub fn is_background(self) -> bool {
        !self.is_foreground()
    }

    /// Whether a background refusal may escalate to the foreground on the
    /// call's behalf: the operator's brief foreground step, or `run_steps`
    /// `foreground_fallback`. Only a call that left `delivery_mode` out may.
    pub fn allows_escalation(self) -> bool {
        matches!(self, Self::BackgroundPreferred)
    }
}

/// The mode an action used that did what its call asked.
impl From<DeliveryMode> for crate::action_record::ActualDelivery {
    fn from(mode: DeliveryMode) -> Self {
        match mode {
            DeliveryMode::Foreground => Self::Foreground,
            _ => Self::Background,
        }
    }
}

/// Environment variable an operator sets when starting the daemon to allow a
/// brief foreground step (trycua/cua#5478). Off by default.
pub const BRIEF_FOREGROUND_ENV: &str = "CUA_DRIVER_ALLOW_BRIEF_FOREGROUND";

/// Whether the operator allowed a brief foreground step for actions that
/// cannot finish in the background.
///
/// When it is on, a tool whose background attempt hits a known platform limit
/// (today: a macOS drag-and-drop session in a native window) repeats only that
/// step in the foreground, then hands the frontmost app and the pointer back,
/// and says so in its result. It is read from the daemon's environment, which
/// the agent can't change, and a call that passes `delivery_mode:"background"`
/// explicitly is never escalated ([`DeliveryMode::allows_escalation`]).
pub fn brief_foreground_allowed() -> bool {
    brief_foreground_flag(std::env::var(BRIEF_FOREGROUND_ENV).ok().as_deref())
}

/// Parse [`BRIEF_FOREGROUND_ENV`]: only `1`, `true`, `yes` or `on`
/// (case-insensitive) turn it on.
pub fn brief_foreground_flag(value: Option<&str>) -> bool {
    matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn brief_foreground_is_off_unless_explicitly_enabled() {
        for off in [
            None,
            Some(""),
            Some("0"),
            Some("false"),
            Some("no"),
            Some("maybe"),
        ] {
            assert!(!super::brief_foreground_flag(off), "{off:?}");
        }
        for on in ["1", "true", "TRUE", " yes ", "on"] {
            assert!(super::brief_foreground_flag(Some(on)), "{on:?}");
        }
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn delivery_mode_parse_fronts_only_on_explicit_foreground() {
        use DeliveryMode::{BackgroundPreferred, BackgroundStrict, Foreground};
        for (args, expected) in [
            (json!({"delivery_mode": "background"}), BackgroundStrict),
            (json!({"delivery_mode": "Background"}), BackgroundStrict),
            (json!({"delivery_mode": "foreground"}), Foreground),
            (json!({"delivery_mode": "Foreground"}), Foreground),
            (json!({"delivery_mode": "FOREGROUND"}), Foreground),
            (json!({}), BackgroundPreferred),
            (json!({"delivery_mode": "garbage"}), BackgroundPreferred),
            (json!({"delivery_mode": "auto"}), BackgroundPreferred),
            (json!({"delivery_mode": null}), BackgroundPreferred),
            (json!({"delivery_mode": 1}), BackgroundPreferred),
        ] {
            let mode = DeliveryMode::from_args(&args);
            assert_eq!(mode, expected, "{args}");
            assert_eq!(mode.is_foreground(), expected == Foreground, "{args}");
            assert_eq!(mode.is_background(), expected != Foreground, "{args}");
        }
    }

    #[test]
    fn only_an_omitted_delivery_mode_allows_escalation() {
        // Omitted: the brief foreground step and run_steps foreground_fallback
        // may escalate a background refusal.
        assert!(DeliveryMode::from_args(&json!({})).allows_escalation());
        assert_eq!(DeliveryMode::default(), DeliveryMode::BackgroundPreferred);
        // Explicit background opts out of both; explicit foreground has
        // nothing to escalate to.
        assert!(
            !DeliveryMode::from_args(&json!({"delivery_mode": "background"})).allows_escalation()
        );
        assert!(
            !DeliveryMode::from_args(&json!({"delivery_mode": "foreground"})).allows_escalation()
        );
    }
}

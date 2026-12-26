// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a session's lock state admits: input and capture admission, the
//! refusals a caller reads, and the guard that refuses at tool entry. An
//! adapter only reports a [`LockState`].

use crate::{
    background_input::refusal_codes,
    protocol::ToolResult,
    tool::{ProtectedResourceOwnership, ProtectedResourceScopeError, Tool, ToolDef},
};
use async_trait::async_trait;
use serde_json::{json, Value};

const SCREEN_LOCKED_CODE: &str = refusal_codes::SCREEN_LOCKED;
const LOCK_UNKNOWN_PREFIX: &str = "foreground_unavailable: the lock state is unknown";
const CAPTURE_SCREEN_LOCKED_SUGGESTION: &str = "Unlock the session and retry to capture a fresh \
    screenshot, or read the accessibility tree with include_screenshot:false.";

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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockScope {
    WindowInput,
    /// Window input whose route addresses or activates the target itself,
    /// without the shared foreground transaction's focus read-back (including
    /// background AT-SPI, MPX, XSendEvent, and `LeaveFocused` foreground runs).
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

fn screen_locked_result(message: String) -> ToolResult {
    let hint = "The Linux session screen is locked, so nothing was sent. Unlock the session and \
                retry; do not retry with foreground delivery while locked.";
    let structured = json!({
        "code": SCREEN_LOCKED_CODE,
        "effect": "refused",
        "reason": message,
        "detail": message,
        "hint": hint,
    });
    ToolResult::error(message).with_structured(structured)
}

fn lock_unknown_result(message: String) -> ToolResult {
    let hint = "The Linux session's lock state could not be confirmed unlocked, so nothing was \
                sent. Confirm the session is unlocked and retry.";
    let structured = json!({
        "code": "foreground_unavailable",
        "effect": "none",
        "reason": message,
        "detail": message,
        "hint": hint,
    });
    ToolResult::error(message).with_structured(structured)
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

/// Structured `screenshot_error` payload for `get_window_state` when a window
/// screenshot is withheld because the Linux session screen is locked.
pub fn window_screenshot_error_payload(window_id: u64, error: &anyhow::Error) -> Value {
    json!({
        "code": SCREEN_LOCKED_CODE,
        "window_id": window_id,
        "reason": error.to_string(),
        "suggestion": CAPTURE_SCREEN_LOCKED_SUGGESTION,
    })
}

/// Outcome of publishing a captured window screenshot while checking for a
/// concurrent screen lock.
#[derive(Debug)]
pub enum ScreenshotPublish<T> {
    /// Publication succeeded (or was skipped for observation-only reads); the
    /// caller may now attach or write the screenshot bytes.
    Published(T),
    /// The session locked before publication completed; withhold the frame
    /// instead of failing the entire `get_window_state` call so the
    /// accessibility tree stays valid.
    WithheldLocked(anyhow::Error),
}

/// Publish a captured window screenshot before any caller writes it to disk,
/// converting a `screen_locked` refusal into
/// [`ScreenshotPublish::WithheldLocked`] while propagating all other errors.
pub fn publish_or_withhold_locked_screenshot<T>(
    publish: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<ScreenshotPublish<T>> {
    match publish() {
        Ok(published) => Ok(ScreenshotPublish::Published(published)),
        Err(error) if is_screen_locked_error(&error) => {
            Ok(ScreenshotPublish::WithheldLocked(error))
        }
        Err(error) => Err(error),
    }
}

/// Convert a lock-refusal error string into a structured [`ToolResult`], or
/// return `None` if `text` is not a screen-lock refusal.
pub fn refusal_from_message(text: &str) -> Option<ToolResult> {
    if is_screen_locked_message(text) {
        return Some(screen_locked_result(text.to_owned()));
    }
    if text.starts_with(LOCK_UNKNOWN_PREFIX) {
        return Some(lock_unknown_result(text.to_owned()));
    }
    None
}

/// Convert a lock-refusal `anyhow::Error` into a structured [`ToolResult`].
pub fn refusal_from_error(error: &anyhow::Error) -> Option<ToolResult> {
    refusal_from_message(&error.to_string())
}

fn check_admission(
    scope: LockScope,
    locked: &LockState,
    focused: Option<bool>,
) -> Option<ToolResult> {
    let Err(error) = admit(scope, locked, focused) else {
        return None;
    };
    Some(refusal_from_error(&error).unwrap_or_else(|| ToolResult::error(error.to_string())))
}

/// Guard isolated input at tool entry, including nested script calls. `probe`
/// reads the session's lock state on a blocking worker.
pub struct ScreenLockGuardTool<T: Tool> {
    inner: T,
    probe: fn() -> LockState,
}

impl<T: Tool> ScreenLockGuardTool<T> {
    pub fn new(inner: T, probe: fn() -> LockState) -> Self {
        Self { inner, probe }
    }
}

#[async_trait]
impl<T: Tool> Tool for ScreenLockGuardTool<T> {
    fn def(&self) -> &ToolDef {
        self.inner.def()
    }

    fn has_independent_input_lane(&self, args: &Value) -> bool {
        self.inner.has_independent_input_lane(args)
    }

    async fn protected_resource_ownership(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> ProtectedResourceOwnership {
        self.inner
            .protected_resource_ownership(adapter_id, args)
            .await
    }

    async fn protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> Result<Option<Value>, ProtectedResourceScopeError> {
        self.inner.protected_resource_scope(adapter_id, args).await
    }

    async fn validate_protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
        approved_scope: &Value,
    ) -> Result<(), ProtectedResourceScopeError> {
        self.inner
            .validate_protected_resource_scope(adapter_id, args, approved_scope)
            .await
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        self.invoke_recorded(args, None).await
    }

    async fn invoke_recorded(
        &self,
        args: Value,
        click: Option<std::sync::Arc<crate::recording::DispatchClick>>,
    ) -> ToolResult {
        let scope = scope_for_args(&args);
        if scope.needs_probe() {
            let locked = crate::desktop_state::spawn_blocking(self.probe)
                .await
                .unwrap_or_else(|error| {
                    LockState::Unknown(format!("lock check task failed: {error}"))
                });
            if let Some(refusal) = check_admission(scope, &locked, None) {
                return refusal;
            }
        }
        self.inner.invoke_recorded(args, click).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security_prompt::PromptInput;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, OnceLock,
    };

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
        assert_eq!(locked.is_error, Some(true));
        let structured = locked.structured_content.unwrap();
        assert_eq!(structured["code"], "screen_locked");
        assert_eq!(structured["effect"], "refused");

        let unknown =
            refusal_from_message("foreground_unavailable: the lock state is unknown (timeout)")
                .unwrap();
        assert_eq!(
            unknown.structured_content.unwrap()["code"],
            "foreground_unavailable"
        );

        assert!(refusal_from_message("screen_locked_other: nope").is_none());
        assert!(refusal_from_message("foreground_unavailable: window lost focus").is_none());
    }

    struct CountingTool {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for CountingTool {
        fn def(&self) -> &ToolDef {
            static DEF: OnceLock<ToolDef> = OnceLock::new();
            DEF.get_or_init(|| ToolDef {
                name: "counting_input".into(),
                description: "test".into(),
                input_schema: json!({"type": "object"}),
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: false,
            })
        }

        async fn invoke(&self, _args: Value) -> ToolResult {
            self.calls.fetch_add(1, Ordering::SeqCst);
            ToolResult::text("sent")
        }
    }

    /// How often the wrapped tool ran, and the guard around it.
    fn guarded(probe: fn() -> LockState) -> (Arc<AtomicUsize>, ScreenLockGuardTool<CountingTool>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let tool = CountingTool {
            calls: calls.clone(),
        };
        (calls, ScreenLockGuardTool::new(tool, probe))
    }

    #[tokio::test]
    async fn the_guard_keeps_the_recorded_click() {
        struct SeesClick(CountingTool);

        #[async_trait]
        impl Tool for SeesClick {
            fn def(&self) -> &ToolDef {
                self.0.def()
            }

            async fn invoke(&self, _args: Value) -> ToolResult {
                ToolResult::text("not recorded")
            }

            async fn invoke_recorded(
                &self,
                _args: Value,
                click: Option<Arc<crate::recording::DispatchClick>>,
            ) -> ToolResult {
                ToolResult::text("recorded").with_structured(json!(click.is_some()))
            }
        }

        let guard = ScreenLockGuardTool::new(
            SeesClick(CountingTool {
                calls: Arc::default(),
            }),
            || LockState::Unlocked,
        );
        let click = Arc::new(crate::recording::DispatchClick::new(2, 1));
        for click in [None, Some(click)] {
            let recorded = click.is_some();
            let result = guard.invoke_recorded(json!({"pid": 1}), click).await;
            assert_eq!(result.structured_content, Some(json!(recorded)));
        }
    }

    #[tokio::test]
    async fn only_direct_host_input_skips_the_lock_probe() {
        use crate::desktop_state::DesktopMode;
        let request = json!({"delivery_mode": "foreground", "window_id": 2});
        let (calls, guard) = guarded(|| LockState::Locked("locked".into()));
        let refused = guard.invoke(request.clone()).await;
        assert_eq!(refused.structured_content.unwrap()["code"], "screen_locked");
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // A probe that panicked would leave the lock unknown and refuse.
        let (calls, guard) = guarded(|| panic!("direct input probed lock"));
        DesktopMode::Foreground
            .scope(async {
                for args in [request.clone(), json!({"scope": "desktop"})] {
                    guard.invoke(args).await;
                }
                assert!(!LockScope::WindowInput.needs_probe());
                assert!(LockScope::Capture.needs_probe());
            })
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(LockScope::WindowInput.needs_probe());
        let refused = guard.invoke(request).await;
        assert_eq!(
            refused.structured_content.unwrap()["code"],
            "foreground_unavailable"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn guard_blocks_locked_and_unknown_even_in_unrestricted_mode() {
        let mut unrestricted = json!({"pid": 1, "window_id": 2, "text": "hi"});
        PromptInput::Allow.stamp(&mut unrestricted);
        let locked = || LockState::Locked("org.gnome.ScreenSaver active".into());
        let unknown = || LockState::Unknown("probe timed out".into());
        for (probe, code) in [
            (locked as fn() -> LockState, "screen_locked"),
            (unknown, "foreground_unavailable"),
        ] {
            let (calls, guard) = guarded(probe);
            let refused = guard.invoke(unrestricted.clone()).await;
            assert_eq!(refused.is_error, Some(true));
            assert_eq!(refused.structured_content.unwrap()["code"], code);
            assert_eq!(calls.load(Ordering::SeqCst), 0);
        }
        for probe in [(|| LockState::Unlocked) as fn() -> LockState, || {
            LockState::Unavailable("no bus".into())
        }] {
            let (calls, guard) = guarded(probe);
            assert_ne!(guard.invoke(json!({"pid": 1})).await.is_error, Some(true));
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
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

    #[test]
    fn publish_or_withhold_preserves_tree_contract_on_lock_and_propagates_other_errors() {
        use cua_driver_contract::{ToolOutput, WindowStateOutput};

        let locked = admit(
            LockScope::Capture,
            &LockState::Locked("org.gnome.ScreenSaver active".into()),
            None,
        )
        .unwrap_err();
        let outcome =
            publish_or_withhold_locked_screenshot(|| Err::<Option<String>, _>(locked)).unwrap();
        let withheld = match outcome {
            ScreenshotPublish::WithheldLocked(err) => err,
            ScreenshotPublish::Published(_) => panic!("expected WithheldLocked"),
        };

        // Simulate a get_window_state response that keeps its AT-SPI tree intact
        // while omitting the stale screenshot.
        let payload = window_screenshot_error_payload(0x2a, &withheld);
        assert_eq!(payload["code"], "screen_locked");
        assert_eq!(payload["window_id"], 0x2a);
        assert!(payload["reason"]
            .as_str()
            .is_some_and(|r| r.starts_with("screen_locked:")));
        assert!(payload["suggestion"]
            .as_str()
            .is_some_and(|s| s.contains("Unlock")));

        let structured = json!({
            "pid": 1234,
            "window_id": 0x2a,
            "element_count": 1,
            "returned_element_count": 1,
            "total_element_count": 1,
            "elements": [{
                "element_index": 0,
                "role": "label",
                "depth": 0,
                "label": "Count: 505",
                "enabled": true,
            }],
            "elements_complete": true,
            "tree_markdown": "- [0] label \"Count: 505\"\n",
            "screenshot_frame_valid": false,
            "screenshot_error": payload,
        });
        let parsed: WindowStateOutput = serde_json::from_value(structured.clone()).unwrap();
        parsed.validate().unwrap();
        assert_eq!(parsed.screenshot_frame_valid, Some(false));
        assert!(parsed.screenshot_width.is_none());
        assert!(parsed.screenshot_height.is_none());
        assert!(parsed.screenshot_file_path.is_none());
        assert_eq!(parsed.element_count, Some(1));
        assert_eq!(structured["elements"][0]["label"], "Count: 505");

        // Ordinary publish failures propagate as Err instead of being withheld.
        let other = publish_or_withhold_locked_screenshot(|| {
            Err::<Option<String>, _>(anyhow::anyhow!("invalid capture binding"))
        })
        .unwrap_err();
        assert!(!is_screen_locked_error(&other));

        let published =
            publish_or_withhold_locked_screenshot(|| Ok(Some("cap-1".to_owned()))).unwrap();
        assert!(matches!(
            published,
            ScreenshotPublish::Published(Some(ref id)) if id == "cap-1"
        ));
    }
}

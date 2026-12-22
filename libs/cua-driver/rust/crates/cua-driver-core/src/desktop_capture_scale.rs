// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Downsizing of `get_desktop_state` screenshots, made transparent to
//! desktop-scope actions on every platform.
//!
//! On macOS, omitting `max_image_dimension` uses the configured default cap
//! (1366 px unless changed via config; pass `0` for the full-size native
//! capture). On Linux and Windows, omitting `max_image_dimension` or passing
//! `0` returns the full-size capture. When a cap downsizes the PNG, the
//! response reports the uncapped size as `screenshot_original_width/height`,
//! and this module remembers the ratio for the calling session. A later
//! desktop-scope action (`scope:"desktop"` or `coordinate_frame:"desktop"`)
//! from the same session has its `x`/`y` (and drag endpoints) scaled back to
//! the uncapped image before the platform tool interprets them, exactly as if
//! the caller had read them off the full-size capture. `capture_id` actions
//! are left alone: their capture binding already maps the exact published
//! image.

use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// Per-session `(x, y)` factors from capped-image pixels to uncapped pixels.
fn scales() -> &'static Mutex<HashMap<String, (f64, f64)>> {
    static SCALES: OnceLock<Mutex<HashMap<String, (f64, f64)>>> = OnceLock::new();
    SCALES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The runtime session key a dispatched call belongs to.
fn session_key(args: &Value) -> Option<&str> {
    args.get("_session_id").and_then(Value::as_str)
}

/// Record (or clear) the calling session's cap after a successful
/// `get_desktop_state`: the latest capture defines the frame of the pixels
/// the caller reads next.
pub fn record_desktop_state(args: &Value, structured: Option<&Value>) {
    let Some(key) = session_key(args) else {
        return;
    };
    let factor = structured.and_then(|s| {
        let axis = |delivered: &str, original: &str| {
            let delivered = s.get(delivered)?.as_f64()?;
            let original = s.get(original)?.as_f64()?;
            (delivered > 0.0 && original > 0.0).then_some(original / delivered)
        };
        Some((
            axis("screenshot_width", "screenshot_original_width")?,
            axis("screenshot_height", "screenshot_original_height")?,
        ))
    });
    let mut scales = scales().lock().unwrap();
    // Write-boundary resurrection guard — checked inside the lock so the
    // ended test is atomic with the map write below. Session teardown marks the
    // episode ended before running hooks that call `forget_session`, so either
    // we observe the ended mark here and bail, or we write first and the hook
    // removes the entry.
    if crate::session::is_session_ended(key) {
        scales.remove(key);
        return;
    }
    match factor {
        Some(factor) if factor != (1.0, 1.0) => {
            scales.insert(key.to_owned(), factor);
        }
        _ => {
            scales.remove(key);
        }
    }
}

/// Forget a session's cap (the session ended).
pub fn forget_session(session: &str) {
    scales().lock().unwrap().remove(session);
}

const X_KEYS: [&str; 3] = ["x", "from_x", "to_x"];
const Y_KEYS: [&str; 3] = ["y", "from_y", "to_y"];

/// Scale a desktop-scope action's coordinates from the session's capped
/// desktop image back to the uncapped one. No-op without a recorded cap, for
/// window-scoped pixels, and for `capture_id` actions.
pub fn map_desktop_args(args: &mut Value) {
    let desktop = args.get("scope").and_then(Value::as_str) == Some("desktop")
        || args.get("coordinate_frame").and_then(Value::as_str) == Some("desktop");
    if !desktop || args.get("capture_id").is_some() {
        return;
    }
    let Some(key) = session_key(args) else {
        return;
    };
    let Some((fx, fy)) = scales().lock().unwrap().get(key).copied() else {
        return;
    };
    for (keys, factor) in [(X_KEYS, fx), (Y_KEYS, fy)] {
        for key in keys {
            if let Some(value) = args.get(key).and_then(Value::as_f64) {
                args[key] = serde_json::json!(value * factor);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authorization::PermissionMode;
    use crate::protocol::ToolResult;
    use crate::session::{
        end_sessions_for_owner, evict_idle_with_prefix, fire_session_end,
        forget_ended_sessions_with_prefix, SessionEndReason,
    };
    use crate::session_authorization::{
        EffectiveAuthorizationContext, SessionAuthorizationRegistry, SessionModeCeiling,
    };
    use crate::tool::{Tool, ToolDef, ToolRegistry, TrustedInvocationEvidence};
    use async_trait::async_trait;
    use serde_json::json;
    use std::sync::{Arc, Barrier, Mutex as StdMutex};
    use std::time::Duration;
    use tokio::sync::Notify;

    fn capped_structured() -> Value {
        json!({
            "platform": "macos",
            "display": "primary",
            "screenshot_width": 960,
            "screenshot_height": 540,
            "screen_width": 960,
            "screen_height": 540,
            "scale_factor": 2.0,
            "screenshot_mime_type": "image/png",
            "screenshot_original_width": 1920,
            "screenshot_original_height": 1080,
        })
    }

    fn has_scale(session: &str) -> bool {
        scales().lock().unwrap().contains_key(session)
    }

    fn unrestricted_context() -> Arc<EffectiveAuthorizationContext> {
        let ceiling = SessionModeCeiling::for_trusted_sessions(
            [PermissionMode::Unrestricted],
            true,
            Duration::from_secs(60),
            Duration::from_secs(30),
        )
        .unwrap();
        SessionAuthorizationRegistry::with_ceiling(ceiling)
            .compatibility_context(PermissionMode::Unrestricted, None)
            .unwrap()
    }

    fn runtime_prefix(context: &EffectiveAuthorizationContext) -> String {
        format!("__cua_runtime_{}:", context.runtime_scope_key())
    }

    struct StubDesktopState {
        def: ToolDef,
        gate: Option<(Arc<Notify>, Arc<Notify>)>,
    }

    impl StubDesktopState {
        fn immediate() -> Self {
            Self::new(None)
        }

        fn gated(entered: Arc<Notify>, release: Arc<Notify>) -> Self {
            Self::new(Some((entered, release)))
        }

        fn new(gate: Option<(Arc<Notify>, Arc<Notify>)>) -> Self {
            Self {
                def: ToolDef {
                    name: "get_desktop_state".into(),
                    description: "test desktop capture".into(),
                    input_schema: json!({
                        "type": "object",
                        "properties": { "session": { "type": "string" } },
                        "additionalProperties": false,
                    }),
                    read_only: true,
                    destructive: false,
                    idempotent: false,
                    open_world: false,
                },
                gate,
            }
        }
    }

    #[async_trait]
    impl Tool for StubDesktopState {
        fn def(&self) -> &ToolDef {
            &self.def
        }

        async fn invoke(&self, _args: Value) -> ToolResult {
            if let Some((entered, release)) = &self.gate {
                entered.notify_one();
                release.notified().await;
            }
            ToolResult::text("ok").with_structured(capped_structured())
        }
    }

    struct StubDesktopAction {
        def: ToolDef,
        last_args: Arc<StdMutex<Option<Value>>>,
    }

    impl StubDesktopAction {
        fn new(last_args: Arc<StdMutex<Option<Value>>>) -> Self {
            Self {
                def: ToolDef {
                    name: "probe".into(),
                    description: "test desktop action".into(),
                    input_schema: json!({
                        "type": "object",
                        "properties": {
                            "session": { "type": "string" },
                            "scope": { "type": "string" },
                            "x": { "type": "number" },
                            "y": { "type": "number" },
                        },
                        "additionalProperties": false,
                    }),
                    read_only: false,
                    destructive: false,
                    idempotent: false,
                    open_world: false,
                },
                last_args,
            }
        }
    }

    #[async_trait]
    impl Tool for StubDesktopAction {
        fn def(&self) -> &ToolDef {
            &self.def
        }

        async fn invoke(&self, args: Value) -> ToolResult {
            *self.last_args.lock().unwrap() = Some(args);
            ToolResult::text("ok")
        }
    }

    struct FailingEndSession {
        def: ToolDef,
    }

    impl FailingEndSession {
        fn new() -> Self {
            Self {
                def: ToolDef {
                    name: "end_session".into(),
                    description: "test failing end_session".into(),
                    input_schema: json!({
                        "type": "object",
                        "properties": { "session": { "type": "string" } },
                        "additionalProperties": false,
                    }),
                    read_only: false,
                    destructive: false,
                    idempotent: false,
                    open_world: false,
                },
            }
        }
    }

    #[async_trait]
    impl Tool for FailingEndSession {
        fn def(&self) -> &ToolDef {
            &self.def
        }

        async fn invoke(&self, _args: Value) -> ToolResult {
            ToolResult::error("end_session failed")
        }
    }

    async fn call_with_transport(
        registry: &ToolRegistry,
        context: &Arc<EffectiveAuthorizationContext>,
        transport: &str,
        tool: &str,
        mut args: Value,
    ) -> ToolResult {
        args["_transport_session_id"] = json!(transport);
        let evidence = TrustedInvocationEvidence::extract_from_adapter_args(&mut args);
        registry
            .invoke_with_context_and_evidence(tool, args, context.clone(), evidence)
            .await
    }

    fn scale_registry(
        desktop: StubDesktopState,
        last_action: Arc<StdMutex<Option<Value>>>,
    ) -> Arc<ToolRegistry> {
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(desktop));
        registry.register(Box::new(StubDesktopAction::new(last_action)));
        registry.register_session_tools();
        Arc::new(registry)
    }

    #[test]
    fn a_capped_capture_scales_later_desktop_pixels_back() {
        let session = json!({"_session_id": "cap-test-a"});
        record_desktop_state(&session, Some(&capped_structured()));
        let mut click = json!({"_session_id": "cap-test-a", "scope": "desktop", "x": 100, "y": 50});
        map_desktop_args(&mut click);
        assert_eq!(
            (click["x"].as_f64(), click["y"].as_f64()),
            (Some(200.0), Some(100.0))
        );

        let mut drag = json!({"_session_id": "cap-test-a", "coordinate_frame": "desktop",
            "from_x": 10, "from_y": 20, "to_x": 30, "to_y": 40});
        map_desktop_args(&mut drag);
        assert_eq!(drag["to_y"].as_f64(), Some(80.0));

        // Window pixels, capture-bound pixels, and other sessions are untouched.
        let mut window = json!({"_session_id": "cap-test-a", "x": 100, "y": 50});
        map_desktop_args(&mut window);
        assert_eq!(window["x"], 100);
        let mut bound =
            json!({"_session_id": "cap-test-a", "scope": "desktop", "capture_id": "c", "x": 100});
        map_desktop_args(&mut bound);
        assert_eq!(bound["x"], 100);
        let mut other = json!({"_session_id": "cap-test-b", "scope": "desktop", "x": 100});
        map_desktop_args(&mut other);
        assert_eq!(other["x"], 100);
        forget_session("cap-test-a");
    }

    #[test]
    fn a_full_size_capture_clears_the_cap() {
        let session = json!({"_session_id": "cap-test-c"});
        record_desktop_state(&session, Some(&capped_structured()));
        record_desktop_state(
            &session,
            Some(&json!({"screenshot_width": 1920, "screenshot_height": 1080})),
        );
        let mut click = json!({"_session_id": "cap-test-c", "scope": "desktop", "x": 100, "y": 50});
        map_desktop_args(&mut click);
        assert_eq!(click["x"], 100);
        assert!(!has_scale("cap-test-c"));
    }

    #[tokio::test]
    async fn session_end_hook_clears_scale_on_idle_timeout_and_label_reuse() {
        let last_action = Arc::new(StdMutex::new(None));
        let registry = scale_registry(StubDesktopState::immediate(), last_action.clone());
        let context = unrestricted_context();
        let prefix = runtime_prefix(&context);
        let runtime_id = context.runtime_session_key("idle-label");

        let res = call_with_transport(
            &registry,
            &context,
            "transport-idle",
            "get_desktop_state",
            json!({ "session": "idle-label" }),
        )
        .await;
        assert_ne!(res.is_error, Some(true), "{res:?}");
        assert!(has_scale(&runtime_id));

        let evicted = evict_idle_with_prefix(Duration::ZERO, &prefix);
        assert!(evicted.contains(&runtime_id), "{evicted:?}");
        assert!(!has_scale(&runtime_id));

        // Reusing the same label after idle eviction starts without the old scale.
        let action = call_with_transport(
            &registry,
            &context,
            "transport-idle",
            "probe",
            json!({ "session": "idle-label", "scope": "desktop", "x": 100, "y": 50 }),
        )
        .await;
        assert_ne!(action.is_error, Some(true), "{action:?}");
        assert_eq!(last_action.lock().unwrap().as_ref().unwrap()["x"], 100);

        let _ = end_sessions_for_owner(
            &context.runtime_session_key("transport-idle"),
            SessionEndReason::ProcessExit,
        );
        forget_ended_sessions_with_prefix(&prefix);
    }

    #[tokio::test]
    async fn session_end_hook_clears_scale_on_transport_disconnect() {
        let last_action = Arc::new(StdMutex::new(None));
        let registry = scale_registry(StubDesktopState::immediate(), last_action.clone());
        let context = unrestricted_context();
        let prefix = runtime_prefix(&context);
        let runtime_id = context.runtime_session_key("disconnect-label");

        let res = call_with_transport(
            &registry,
            &context,
            "transport-drop",
            "get_desktop_state",
            json!({ "session": "disconnect-label" }),
        )
        .await;
        assert_ne!(res.is_error, Some(true), "{res:?}");
        assert!(has_scale(&runtime_id));

        assert_eq!(
            end_sessions_for_owner(
                &context.runtime_session_key("transport-drop"),
                SessionEndReason::ProcessExit,
            ),
            1
        );
        assert!(!has_scale(&runtime_id));

        // A new transport reusing the released label sees unscaled coordinates.
        let action = call_with_transport(
            &registry,
            &context,
            "transport-next",
            "probe",
            json!({ "session": "disconnect-label", "scope": "desktop", "x": 100, "y": 50 }),
        )
        .await;
        assert_ne!(action.is_error, Some(true), "{action:?}");
        assert_eq!(last_action.lock().unwrap().as_ref().unwrap()["x"], 100);

        let _ = end_sessions_for_owner(
            &context.runtime_session_key("transport-next"),
            SessionEndReason::ProcessExit,
        );
        forget_ended_sessions_with_prefix(&prefix);
    }

    #[tokio::test]
    async fn explicit_end_session_clears_scale_and_revival_starts_unscaled() {
        let last_action = Arc::new(StdMutex::new(None));
        let registry = scale_registry(StubDesktopState::immediate(), last_action.clone());
        let context = unrestricted_context();
        let prefix = runtime_prefix(&context);
        let runtime_id = context.runtime_session_key("explicit-label");

        let res = call_with_transport(
            &registry,
            &context,
            "transport-explicit",
            "get_desktop_state",
            json!({ "session": "explicit-label" }),
        )
        .await;
        assert_ne!(res.is_error, Some(true), "{res:?}");
        assert!(has_scale(&runtime_id));

        let ended = call_with_transport(
            &registry,
            &context,
            "transport-explicit",
            "end_session",
            json!({ "session": "explicit-label" }),
        )
        .await;
        assert_ne!(ended.is_error, Some(true), "{ended:?}");
        assert!(!has_scale(&runtime_id));

        let started = call_with_transport(
            &registry,
            &context,
            "transport-explicit",
            "start_session",
            json!({ "session": "explicit-label" }),
        )
        .await;
        assert_ne!(started.is_error, Some(true), "{started:?}");
        assert!(!has_scale(&runtime_id));

        let action = call_with_transport(
            &registry,
            &context,
            "transport-explicit",
            "probe",
            json!({ "session": "explicit-label", "scope": "desktop", "x": 100, "y": 50 }),
        )
        .await;
        assert_ne!(action.is_error, Some(true), "{action:?}");
        assert_eq!(last_action.lock().unwrap().as_ref().unwrap()["x"], 100);

        let _ = call_with_transport(
            &registry,
            &context,
            "transport-explicit",
            "end_session",
            json!({ "session": "explicit-label" }),
        )
        .await;
        forget_ended_sessions_with_prefix(&prefix);
    }

    #[tokio::test]
    async fn failed_and_foreign_end_session_do_not_wipe_active_session_scale() {
        // 1. A failing end_session returning is_error=true leaves the scale intact.
        let mut failing_registry = ToolRegistry::new();
        failing_registry.register(Box::new(StubDesktopState::immediate()));
        failing_registry.register(Box::new(FailingEndSession::new()));
        let context = unrestricted_context();
        let prefix = runtime_prefix(&context);
        let runtime_id = context.runtime_session_key("fail-label");

        let res = call_with_transport(
            &failing_registry,
            &context,
            "transport-fail",
            "get_desktop_state",
            json!({ "session": "fail-label" }),
        )
        .await;
        assert_ne!(res.is_error, Some(true), "{res:?}");
        assert!(has_scale(&runtime_id));

        let failed = call_with_transport(
            &failing_registry,
            &context,
            "transport-fail",
            "end_session",
            json!({ "session": "fail-label" }),
        )
        .await;
        assert_eq!(failed.is_error, Some(true), "{failed:?}");
        assert!(has_scale(&runtime_id), "failed end_session wiped scale");

        let _ = end_sessions_for_owner(
            &context.runtime_session_key("transport-fail"),
            SessionEndReason::ProcessExit,
        );
        assert!(!has_scale(&runtime_id));
        forget_ended_sessions_with_prefix(&prefix);

        // 2. A foreign transport calling EndSessionTool cannot wipe the owner's scale.
        let last_action = Arc::new(StdMutex::new(None));
        let registry = scale_registry(StubDesktopState::immediate(), last_action.clone());
        let context = unrestricted_context();
        let prefix = runtime_prefix(&context);
        let runtime_id = context.runtime_session_key("owned-label");

        let res = call_with_transport(
            &registry,
            &context,
            "transport-owner",
            "get_desktop_state",
            json!({ "session": "owned-label" }),
        )
        .await;
        assert_ne!(res.is_error, Some(true), "{res:?}");
        assert!(has_scale(&runtime_id));

        let _ = call_with_transport(
            &registry,
            &context,
            "transport-foreign",
            "end_session",
            json!({ "session": "owned-label" }),
        )
        .await;
        assert!(has_scale(&runtime_id), "foreign end_session wiped scale");

        let action = call_with_transport(
            &registry,
            &context,
            "transport-owner",
            "probe",
            json!({ "session": "owned-label", "scope": "desktop", "x": 100, "y": 50 }),
        )
        .await;
        assert_ne!(action.is_error, Some(true), "{action:?}");
        assert_eq!(
            last_action
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .get("x")
                .and_then(Value::as_f64),
            Some(200.0)
        );

        let _ = call_with_transport(
            &registry,
            &context,
            "transport-owner",
            "end_session",
            json!({ "session": "owned-label" }),
        )
        .await;
        forget_ended_sessions_with_prefix(&prefix);
    }

    #[tokio::test]
    async fn in_flight_get_desktop_state_finishing_after_deferred_end_does_not_leak_scale() {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let last_action = Arc::new(StdMutex::new(None));
        let registry = scale_registry(
            StubDesktopState::gated(entered.clone(), release.clone()),
            last_action,
        );
        let context = unrestricted_context();
        let prefix = runtime_prefix(&context);
        let runtime_id = context.runtime_session_key("deferred-label");

        // Seed an active scale so we also confirm the pending end_session error
        // does not prematurely wipe it while the in-flight call is still running.
        record_desktop_state(
            &json!({ "_session_id": runtime_id }),
            Some(&capped_structured()),
        );
        assert!(has_scale(&runtime_id));

        let reg_for_task = registry.clone();
        let ctx_for_task = context.clone();
        let in_flight = tokio::spawn(async move {
            call_with_transport(
                &reg_for_task,
                &ctx_for_task,
                "transport-deferred",
                "get_desktop_state",
                json!({ "session": "deferred-label" }),
            )
            .await
        });

        entered.notified().await;
        let pending = call_with_transport(
            &registry,
            &context,
            "transport-deferred",
            "end_session",
            json!({ "session": "deferred-label" }),
        )
        .await;
        assert_eq!(pending.is_error, Some(true), "{pending:?}");
        assert_eq!(
            pending
                .structured_content
                .as_ref()
                .and_then(|v| v.get("code"))
                .and_then(Value::as_str),
            Some("session_cleanup_pending")
        );
        assert!(
            has_scale(&runtime_id),
            "pending end_session should defer cleanup until the in-flight call completes"
        );

        release.notify_one();
        let capture = in_flight.await.unwrap();
        assert_ne!(capture.is_error, Some(true), "{capture:?}");
        assert!(
            !has_scale(&runtime_id),
            "deferred end must clear scale once the in-flight get_desktop_state finishes"
        );
        assert!(crate::session::is_session_ended(&runtime_id));

        forget_ended_sessions_with_prefix(&prefix);
    }

    #[test]
    fn late_record_for_ended_session_does_not_resurrect_scale() {
        let prefix = format!("desktop-scale-late-{}-", std::process::id());
        let sid = format!("{prefix}ended");
        assert!(fire_session_end(&sid));

        // Recording after session end must not insert into SCALES.
        record_desktop_state(&json!({ "_session_id": sid }), Some(&capped_structured()));
        assert!(!has_scale(&sid));
        let mut click = json!({ "_session_id": sid, "scope": "desktop", "x": 100, "y": 50 });
        map_desktop_args(&mut click);
        assert_eq!(click["x"], 100);

        // Even if an entry was somehow left behind without a registry hook,
        // recording for an ended session removes it rather than keeping it.
        scales().lock().unwrap().insert(sid.clone(), (2.0, 2.0));
        record_desktop_state(&json!({ "_session_id": sid }), Some(&capped_structured()));
        assert!(!has_scale(&sid));

        forget_ended_sessions_with_prefix(&prefix);
    }

    #[test]
    fn concurrent_record_and_session_end_never_leaves_stale_scale() {
        let _registry = ToolRegistry::new();
        let prefix = format!("desktop-scale-race-{}-", std::process::id());
        for i in 0..200 {
            let sid = format!("{prefix}{i}");
            let barrier = Arc::new(Barrier::new(2));
            let b_rec = barrier.clone();
            let sid_rec = sid.clone();
            let recorder = std::thread::spawn(move || {
                b_rec.wait();
                record_desktop_state(
                    &json!({ "_session_id": sid_rec }),
                    Some(&capped_structured()),
                );
            });
            let b_end = barrier.clone();
            let sid_end = sid.clone();
            let ender = std::thread::spawn(move || {
                b_end.wait();
                fire_session_end(&sid_end);
            });
            recorder.join().unwrap();
            ender.join().unwrap();
            assert!(
                !has_scale(&sid),
                "iteration {i}: stale scale left behind after concurrent session end"
            );
        }
        forget_ended_sessions_with_prefix(&prefix);
    }
}

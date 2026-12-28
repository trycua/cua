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
//! and this module remembers the ratio for the calling session; an uncapped
//! capture records `(1.0, 1.0)` so callers that require a prior desktop
//! screenshot (via [`require_desktop_state`]) can distinguish a full-size
//! capture from a session that has never called `get_desktop_state`. A later
//! desktop-scope action (`scope:"desktop"` or `coordinate_frame:"desktop"`)
//! from the same session has its `x`/`y` (and drag endpoints) scaled back to
//! the uncapped image before the platform tool interprets them, exactly as if
//! the caller had read them off the full-size capture. Non-null `capture_id`
//! actions and trusted in-process native-pixel calls
//! ([`NATIVE_WINDOW_PIXELS_ARG`]) are left alone: their capture binding or
//! host already supplies the exact target frame.

use crate::call::{Call, Pixels};
use crate::element_token::SESSION_SCOPED_SNAPSHOTS;
use crate::observations::NATIVE_WINDOW_PIXELS_ARG;
use crate::{observations::ObservationRefusal, os_backend::Refusal};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// Per-session `(x, y)` factors from delivered-image pixels to uncapped pixels.
/// Presence indicates a valid `get_desktop_state` screenshot is recorded for
/// the session; `(1.0, 1.0)` represents an uncapped (full-size) capture.
fn scales() -> &'static Mutex<HashMap<String, (f64, f64)>> {
    static SCALES: OnceLock<Mutex<HashMap<String, (f64, f64)>>> = OnceLock::new();
    SCALES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The runtime session key a dispatched call belongs to.
fn session_key(args: &Value) -> Option<&str> {
    args.get("_session_id").and_then(Value::as_str)
}

fn positive_f64(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|&v| v.is_finite() && v > 0.0)
}

fn is_desktop_args(args: &Value) -> bool {
    args.get("scope").and_then(Value::as_str) == Some("desktop")
        || args.get("coordinate_frame").and_then(Value::as_str) == Some("desktop")
}

fn has_capture_id(args: &Value) -> bool {
    args.get("capture_id").is_some_and(|v| !v.is_null())
}

fn is_native_pixels(args: &Value) -> bool {
    args.get(NATIVE_WINDOW_PIXELS_ARG) == Some(&Value::Bool(true))
}

fn has_desktop_coords(args: &Value) -> bool {
    let has_scalar = X_KEYS
        .iter()
        .chain(Y_KEYS.iter())
        .any(|key| args.get(*key).is_some_and(Value::is_number));
    let has_path = args
        .get("path")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.iter().any(|item| {
                item.as_array()
                    .filter(|pair| pair.len() == 2)
                    .is_some_and(|pair| pair[0].is_number() && pair[1].is_number())
            })
        });
    has_scalar || has_path
}

fn is_observation_only(args: &Value, structured: Option<&Value>) -> bool {
    let flag = |value: &Value, key: &str| value.get(key).and_then(Value::as_bool) == Some(true);
    flag(args, "display_only")
        || flag(args, "_observation_only")
        || structured.is_some_and(|s| flag(s, "display_only") || flag(s, "_observation_only"))
}

/// Record (or clear) the calling session's capture scale after a successful
/// `get_desktop_state`: the latest capture defines the frame of the pixels
/// the caller reads next. An uncapped capture with positive screenshot
/// dimensions records `(1.0, 1.0)`; missing or malformed dimensions clear any
/// previous record. Preview/observation-only reads (`display_only` or
/// `_observation_only` set to `true` in `args` or `structured`) are ignored so
/// they neither establish desktop context nor overwrite an existing scale.
pub fn record_desktop_state(args: &Value, structured: Option<&Value>) {
    if is_observation_only(args, structured) {
        return;
    }
    let Some(key) = session_key(args) else {
        return;
    };
    let factor = structured.and_then(|s| {
        let delivered_w = positive_f64(s.get("screenshot_width"))?;
        let delivered_h = positive_f64(s.get("screenshot_height"))?;
        let original_w = s.get("screenshot_original_width").filter(|v| !v.is_null());
        let original_h = s.get("screenshot_original_height").filter(|v| !v.is_null());
        match (original_w, original_h) {
            (None, None) => Some((1.0, 1.0)),
            (Some(original_w), Some(original_h)) => {
                let fx = positive_f64(Some(original_w))? / delivered_w;
                let fy = positive_f64(Some(original_h))? / delivered_h;
                (fx.is_finite() && fy.is_finite()).then_some((fx, fy))
            }
            // Only one original axis present: do not silently treat as uncapped.
            _ => None,
        }
    });
    let mut scales = scales().lock().unwrap_or_else(|e| e.into_inner());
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
        Some(factor) => {
            scales.insert(key.to_owned(), factor);
        }
        None => {
            scales.remove(key);
        }
    }
}

/// Forget a session's recorded desktop capture (the session ended).
pub fn forget_session(session: &str) {
    scales()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(session);
}

const X_KEYS: [&str; 3] = ["x", "from_x", "to_x"];
const Y_KEYS: [&str; 3] = ["y", "from_y", "to_y"];

/// Reserved dispatch argument capturing the exact lookup outcome observed by
/// [`map_desktop_args_for_dispatch`], closing any TOCTOU window where a
/// concurrent `get_desktop_state` finishes between dispatch mapping and tool
/// invocation. Stripped from all caller input by `sanitize_reserved_args` and
/// overwritten at dispatch.
const DESKTOP_CONTEXT_ARG: &str = "_desktop_capture_state";

/// Which desktop screenshot a desktop-scoped call's coordinates were read
/// from, as seen when dispatch scaled them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DesktopRead {
    Mapped,
    SessionMissing,
    NeverRead,
}

impl DesktopRead {
    fn as_str(self) -> &'static str {
        match self {
            Self::Mapped => "mapped",
            Self::SessionMissing => "session_missing",
            Self::NeverRead => "desktop_never_read",
        }
    }

    pub(crate) fn from_args(args: &Value) -> Option<Self> {
        let stamp = args[DESKTOP_CONTEXT_ARG].as_str()?;
        [Self::Mapped, Self::SessionMissing, Self::NeverRead]
            .into_iter()
            .find(|read| read.as_str() == stamp)
    }
}

/// Scale a desktop-scope action's coordinates from the session's capped
/// desktop image back to the uncapped one. No-op without a recorded cap, for
/// window-scoped pixels, for non-null `capture_id` actions, and for trusted
/// in-process native-pixel calls, which all return `None`.
pub(crate) fn map_desktop_args(args: &mut Value) -> Option<DesktopRead> {
    if !is_desktop_args(args)
        || has_capture_id(args)
        || is_native_pixels(args)
        || !has_desktop_coords(args)
    {
        return None;
    }
    let Some(key) = session_key(args) else {
        return Some(DesktopRead::SessionMissing);
    };
    let Some((fx, fy)) = scales()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(key)
        .copied()
    else {
        return Some(DesktopRead::NeverRead);
    };
    if (fx, fy) != (1.0, 1.0) {
        for (keys, factor) in [(X_KEYS, fx), (Y_KEYS, fy)] {
            for coord_key in keys {
                if let Some(value) = args.get(coord_key).and_then(Value::as_f64) {
                    args[coord_key] = json!(value * factor);
                }
            }
        }
        if let Some(path) = args.get_mut("path").and_then(Value::as_array_mut) {
            for point in path.iter_mut() {
                let Some(pair) = point.as_array().filter(|pair| pair.len() == 2) else {
                    continue;
                };
                if let (Some(x), Some(y)) = (pair[0].as_f64(), pair[1].as_f64()) {
                    *point = json!([x * fx, y * fy]);
                }
            }
        }
    }
    Some(DesktopRead::Mapped)
}

/// Dispatch-boundary wrapper around [`map_desktop_args`] that also
/// stamps the reserved [`DESKTOP_CONTEXT_ARG`] attestation so downstream
/// [`require_desktop_state`] calls observe the exact same snapshot state that
/// was used to scale `args`.
pub(crate) fn map_desktop_args_for_dispatch(args: &mut Value) {
    if let Some(object) = args.as_object_mut() {
        object.remove(DESKTOP_CONTEXT_ARG);
    }
    let Some(read) = map_desktop_args(args) else {
        return;
    };
    if let Some(object) = args.as_object_mut() {
        object.insert(
            DESKTOP_CONTEXT_ARG.to_owned(),
            Value::String(read.as_str().to_owned()),
        );
    }
}

/// Require that `call` was accompanied by a `get_desktop_state` screenshot in
/// the calling session, unless the call is not desktop-scoped or is bypassed
/// by a non-null `capture_id` or trusted in-process native pixels
/// ([`NATIVE_WINDOW_PIXELS_ARG`]).
///
/// Matches the `screenshot_context_missing` refusal contract used by
/// `Observations` and `coordinate_space` (`reason`: `"desktop_never_read"` or
/// `"session_missing"`). When invoked through [`crate::tool::ToolRegistry`],
/// this reads the dispatch-time attestation stamped atomically with
/// coordinate scaling by [`map_desktop_args_for_dispatch`]; direct calls
/// inspect the session store.
pub fn require_desktop_state(tool: &'static str, call: &Call) -> Result<(), Refusal> {
    if !call.desktop_frame || call.capture_id.is_some() || call.pixels == Pixels::Native {
        return Ok(());
    }
    let read = call.desktop_read.unwrap_or_else(|| match call.session() {
        None => DesktopRead::SessionMissing,
        Some(key)
            if scales()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(key) =>
        {
            DesktopRead::Mapped
        }
        Some(_) => DesktopRead::NeverRead,
    });
    match read {
        DesktopRead::Mapped => Ok(()),
        missing => {
            let why = match missing {
                DesktopRead::SessionMissing => "the call names no session",
                _ => "this session has read no desktop screenshot",
            };
            let message = format!(
                "{tool}: desktop coordinates are pixels of a desktop screenshot, and {why}. Call \
                 get_desktop_state and take x,y from its image. {SESSION_SCOPED_SNAPSHOTS}"
            );
            let hint = Some(SESSION_SCOPED_SNAPSHOTS);
            let code = "screenshot_context_missing";
            let refusal = ObservationRefusal::capture(code, message, hint);
            Err(refusal.because(missing.as_str()).into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ToolResult;

    fn require_desktop_state(tool: &'static str, args: &Value) -> Result<(), ToolResult> {
        super::require_desktop_state(tool, &Call::parse(args)).map_err(ToolResult::from)
    }

    use crate::authorization::PermissionMode;
    use crate::session::{
        end_sessions_for_owner, evict_idle_with_prefix, fire_session_end,
        forget_ended_sessions_with_prefix, SessionEndReason,
    };
    use crate::session_authorization::{
        EffectiveAuthorizationContext, SessionAuthorizationRegistry, SessionModeCeiling,
    };
    use crate::tool::{Tool, ToolDef, ToolRegistry, TrustedInvocationEvidence};
    use async_trait::async_trait;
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
        scales()
            .lock()
            .unwrap()
            .get(session)
            .is_some_and(|&factor| factor != (1.0, 1.0))
    }

    fn has_capture(session: &str) -> bool {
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
        let _ = map_desktop_args(&mut click);
        assert_eq!(
            (click["x"].as_f64(), click["y"].as_f64()),
            (Some(200.0), Some(100.0))
        );

        let mut drag = json!({"_session_id": "cap-test-a", "coordinate_frame": "desktop",
            "from_x": 10, "from_y": 20, "to_x": 30, "to_y": 40});
        let _ = map_desktop_args(&mut drag);
        assert_eq!(drag["to_y"].as_f64(), Some(80.0));

        let mut drag_path = json!({"_session_id": "cap-test-a", "scope": "desktop",
            "path": [[10, 20], [15, 25], [30, 40]]});
        assert_eq!(map_desktop_args(&mut drag_path), Some(DesktopRead::Mapped));
        assert_eq!(
            drag_path["path"],
            json!([[20.0, 40.0], [30.0, 50.0], [60.0, 80.0]])
        );

        // Window pixels, capture-bound pixels, and other sessions are untouched.
        let mut window = json!({"_session_id": "cap-test-a", "x": 100, "y": 50});
        let _ = map_desktop_args(&mut window);
        assert_eq!(window["x"], 100);
        let mut bound =
            json!({"_session_id": "cap-test-a", "scope": "desktop", "capture_id": "c", "x": 100});
        let _ = map_desktop_args(&mut bound);
        assert_eq!(bound["x"], 100);
        let mut other = json!({"_session_id": "cap-test-b", "scope": "desktop", "x": 100});
        let _ = map_desktop_args(&mut other);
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
        let _ = map_desktop_args(&mut click);
        assert_eq!(click["x"], 100);
        assert!(!has_scale("cap-test-c"));
        assert!(has_capture("cap-test-c"));
        assert!(require_desktop_state("scroll", &click).is_ok());

        forget_session("cap-test-c");
        assert!(!has_capture("cap-test-c"));
        let err = require_desktop_state("scroll", &click).unwrap_err();
        let structured = err.structured_content.unwrap();
        assert_eq!(structured["code"], "screenshot_context_missing");
        assert_eq!(structured["reason"], "desktop_never_read");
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
        let _ = map_desktop_args(&mut click);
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
                !has_capture(&sid),
                "iteration {i}: stale scale left behind after concurrent session end"
            );
        }
        forget_ended_sessions_with_prefix(&prefix);
    }

    #[test]
    fn require_desktop_state_handles_missing_uncapped_capped_malformed_and_bypasses() {
        let prefix = format!("desktop-req-{}-", std::process::id());
        let sid_a = format!("{prefix}a");
        let sid_b = format!("{prefix}b");

        // Missing _session_id reports session_missing.
        let no_session = json!({"scope": "desktop", "x": 100, "y": 50});
        let err = require_desktop_state("scroll", &no_session).unwrap_err();
        let body = err.structured_content.unwrap();
        assert_eq!(body["code"], "screenshot_context_missing");
        assert_eq!(body["reason"], "session_missing");
        assert_eq!(body["pid"], Value::Null);
        assert_eq!(body["window_id"], Value::Null);
        assert_eq!(body["hint"], SESSION_SCOPED_SNAPSHOTS);

        // Fresh session reports desktop_never_read.
        let scroll_a = json!({"_session_id": sid_a, "scope": "desktop", "x": 100, "y": 50});
        let err = require_desktop_state("scroll", &scroll_a).unwrap_err();
        let body = err.structured_content.unwrap();
        assert_eq!(body["code"], "screenshot_context_missing");
        assert_eq!(body["reason"], "desktop_never_read");
        assert_eq!(body["hint"], SESSION_SCOPED_SNAPSHOTS);

        // Window-scoped, non-null capture_id, and trusted native pixels bypass.
        let window_call = json!({"_session_id": sid_a, "scope": "window", "x": 100, "y": 50});
        assert!(require_desktop_state("scroll", &window_call).is_ok());

        let mut bound = json!({
            "_session_id": sid_a,
            "scope": "desktop",
            "capture_id": "cap-1",
            "x": 100,
            "y": 50
        });
        assert_eq!(map_desktop_args(&mut bound), None);
        assert!(require_desktop_state("scroll", &bound).is_ok());

        let mut native = json!({
            "_session_id": sid_a,
            "scope": "desktop",
            NATIVE_WINDOW_PIXELS_ARG: true,
            "x": 100,
            "y": 50
        });
        assert_eq!(map_desktop_args(&mut native), None);
        assert!(require_desktop_state("scroll", &native).is_ok());

        // Null capture_id is treated as absent (refused before capture, scaled after).
        let mut null_cap = json!({
            "_session_id": sid_a,
            "scope": "desktop",
            "capture_id": null,
            "x": 100,
            "y": 50
        });
        assert_eq!(
            map_desktop_args(&mut null_cap),
            Some(DesktopRead::NeverRead)
        );
        assert_eq!(
            require_desktop_state("scroll", &null_cap)
                .unwrap_err()
                .structured_content
                .unwrap()["reason"],
            "desktop_never_read"
        );

        // Keystroke-only desktop calls have no coordinates and are not applicable.
        let mut key_only = json!({"_session_id": sid_a, "scope": "desktop", "keys": ["f5"]});
        map_desktop_args_for_dispatch(&mut key_only);
        assert!(key_only.get(DESKTOP_CONTEXT_ARG).is_none());

        // Capped capture enables sid_a, scales null capture_id, skips native pixels,
        // and does not leak into sid_b.
        record_desktop_state(&json!({"_session_id": sid_a}), Some(&capped_structured()));
        assert!(has_scale(&sid_a));
        assert!(has_capture(&sid_a));
        assert!(require_desktop_state("scroll", &scroll_a).is_ok());
        assert_eq!(map_desktop_args(&mut null_cap), Some(DesktopRead::Mapped));
        assert_eq!(null_cap["x"].as_f64(), Some(200.0));
        assert_eq!(null_cap["y"].as_f64(), Some(100.0));

        assert_eq!(map_desktop_args(&mut native), None);
        assert_eq!(native["x"], 100);
        assert_eq!(native["y"], 50);

        let scroll_b = json!({"_session_id": sid_b, "scope": "desktop", "x": 100, "y": 50});
        assert_eq!(
            require_desktop_state("scroll", &scroll_b)
                .unwrap_err()
                .structured_content
                .unwrap()["reason"],
            "desktop_never_read"
        );

        // Uncapped capture (including explicit null screenshot_original_*) keeps capture present.
        let uncapped = json!({
            "screenshot_width": 3024,
            "screenshot_height": 1964,
            "screenshot_original_width": null,
            "screenshot_original_height": null,
        });
        record_desktop_state(&json!({"_session_id": sid_a}), Some(&uncapped));
        assert!(!has_scale(&sid_a));
        assert!(has_capture(&sid_a));
        assert!(require_desktop_state("scroll", &scroll_a).is_ok());

        // Malformed or partial dimensions clear the prior capture instead of keeping it.
        for bad in [
            None,
            Some(json!({})),
            Some(json!({"screenshot_width": 0, "screenshot_height": 1080})),
            Some(json!({"screenshot_width": 1920, "screenshot_height": -1})),
            Some(json!({
                "screenshot_width": 1280,
                "screenshot_height": 831,
                "screenshot_original_width": 3024
            })),
            Some(json!({
                "screenshot_width": 1280,
                "screenshot_height": 831,
                "screenshot_original_width": 3024,
                "screenshot_original_height": 0
            })),
        ] {
            record_desktop_state(&json!({"_session_id": sid_a}), Some(&capped_structured()));
            assert!(has_capture(&sid_a));
            record_desktop_state(&json!({"_session_id": sid_a}), bad.as_ref());
            assert!(!has_capture(&sid_a), "{bad:?}");
            assert!(require_desktop_state("scroll", &scroll_a).is_err());
        }

        forget_session(&sid_a);
        forget_session(&sid_b);
    }

    #[tokio::test]
    async fn uncapped_capture_clears_on_session_end_and_dispatch_attestation_closes_toctou() {
        let prefix = format!("desktop-toctou-{}-", std::process::id());
        let sid = format!("{prefix}race");

        // TOCTOU: map runs before any capture, then a capped capture completes
        // before require_desktop_state runs. Unscaled coordinates must still refuse.
        let mut args = json!({"_session_id": sid, "scope": "desktop", "x": 100, "y": 50});
        map_desktop_args_for_dispatch(&mut args);
        assert_eq!(args["x"], 100);
        assert_eq!(args[DESKTOP_CONTEXT_ARG], "desktop_never_read");

        record_desktop_state(&json!({"_session_id": sid}), Some(&capped_structured()));
        let err = require_desktop_state("scroll", &args).unwrap_err();
        assert_eq!(
            err.structured_content.unwrap()["reason"],
            "desktop_never_read"
        );

        // Conversely, once dispatch scaled the coordinates under a recorded capture,
        // a later forget_session does not flip the already-mapped call to a refusal.
        let mut mapped = json!({"_session_id": sid, "scope": "desktop", "x": 100, "y": 50});
        map_desktop_args_for_dispatch(&mut mapped);
        assert_eq!(mapped["x"].as_f64(), Some(200.0));
        assert_eq!(mapped[DESKTOP_CONTEXT_ARG], "mapped");
        forget_session(&sid);
        assert!(require_desktop_state("scroll", &mapped).is_ok());

        // A late uncapped capture for an ended session is not stored.
        let ended = format!("{prefix}ended");
        assert!(fire_session_end(&ended));
        record_desktop_state(
            &json!({"_session_id": ended}),
            Some(&json!({"screenshot_width": 3024, "screenshot_height": 1964})),
        );
        assert!(!has_capture(&ended));
        forget_ended_sessions_with_prefix(&prefix);

        // Forged _desktop_capture_state is stripped and overwritten at registry dispatch,
        // and uncapped captures are cleared by explicit end_session and idle eviction.
        let last_action = Arc::new(StdMutex::new(None));
        let mut registry = ToolRegistry::new();
        struct UncappedDesktop(ToolDef);
        #[async_trait]
        impl Tool for UncappedDesktop {
            fn def(&self) -> &ToolDef {
                &self.0
            }
            async fn invoke(&self, _args: Value) -> ToolResult {
                ToolResult::text("ok").with_structured(json!({
                    "platform": "macos",
                    "display": "primary",
                    "screenshot_width": 3024,
                    "screenshot_height": 1964,
                    "screen_width": 1512,
                    "screen_height": 982,
                    "scale_factor": 2.0,
                    "screenshot_mime_type": "image/png",
                }))
            }
        }
        registry.register(Box::new(UncappedDesktop(ToolDef {
            name: "get_desktop_state".into(),
            description: "uncapped".into(),
            input_schema: json!({"type": "object", "properties": {"session": {"type": "string"}}}),
            read_only: true,
            destructive: false,
            idempotent: false,
            open_world: false,
        })));
        registry.register(Box::new(StubDesktopAction::new(last_action.clone())));
        registry.register_session_tools();

        let context = unrestricted_context();
        let rt_prefix = runtime_prefix(&context);
        let runtime_id = context.runtime_session_key("uncapped-label");

        let _ = call_with_transport(
            &registry,
            &context,
            "t-uncap",
            "probe",
            json!({
                "session": "uncapped-label",
                "scope": "desktop",
                "x": 100,
                "y": 50,
                DESKTOP_CONTEXT_ARG: "mapped",
                NATIVE_WINDOW_PIXELS_ARG: true,
            }),
        )
        .await;
        let seen = last_action.lock().unwrap().take().unwrap();
        assert_eq!(seen[DESKTOP_CONTEXT_ARG], "desktop_never_read");
        assert!(seen.get(NATIVE_WINDOW_PIXELS_ARG).is_none());
        assert_eq!(
            require_desktop_state("scroll", &seen)
                .unwrap_err()
                .structured_content
                .unwrap()["reason"],
            "desktop_never_read"
        );

        let shot = call_with_transport(
            &registry,
            &context,
            "t-uncap",
            "get_desktop_state",
            json!({"session": "uncapped-label"}),
        )
        .await;
        assert_ne!(shot.is_error, Some(true), "{shot:?}");
        assert!(has_capture(&runtime_id));
        assert!(!has_scale(&runtime_id));

        let _ = call_with_transport(
            &registry,
            &context,
            "t-uncap",
            "probe",
            json!({"session": "uncapped-label", "scope": "desktop", "x": 100, "y": 50}),
        )
        .await;
        let seen = last_action.lock().unwrap().take().unwrap();
        assert_eq!(seen[DESKTOP_CONTEXT_ARG], "mapped");
        assert!(require_desktop_state("scroll", &seen).is_ok());

        let ended = call_with_transport(
            &registry,
            &context,
            "t-uncap",
            "end_session",
            json!({"session": "uncapped-label"}),
        )
        .await;
        assert_ne!(ended.is_error, Some(true), "{ended:?}");
        assert!(!has_capture(&runtime_id));

        let _ = call_with_transport(
            &registry,
            &context,
            "t-uncap",
            "start_session",
            json!({"session": "uncapped-label"}),
        )
        .await;
        let _ = call_with_transport(
            &registry,
            &context,
            "t-uncap",
            "probe",
            json!({"session": "uncapped-label", "scope": "desktop", "x": 100, "y": 50}),
        )
        .await;
        let seen = last_action.lock().unwrap().take().unwrap();
        assert_eq!(seen[DESKTOP_CONTEXT_ARG], "desktop_never_read");

        let _ = call_with_transport(
            &registry,
            &context,
            "t-uncap",
            "get_desktop_state",
            json!({"session": "uncapped-label"}),
        )
        .await;
        assert!(has_capture(&runtime_id));
        let evicted = evict_idle_with_prefix(Duration::ZERO, &rt_prefix);
        assert!(evicted.contains(&runtime_id), "{evicted:?}");
        assert!(!has_capture(&runtime_id));

        let _ = end_sessions_for_owner(
            &context.runtime_session_key("t-uncap"),
            SessionEndReason::ProcessExit,
        );
        forget_ended_sessions_with_prefix(&rt_prefix);
    }

    #[test]
    fn display_only_and_observation_only_captures_do_not_record_or_overwrite_scale() {
        let sid = format!("desktop-preview-only-{}", std::process::id());
        let scroll = json!({"_session_id": sid, "scope": "desktop", "x": 100, "y": 50});
        let preview_variants = |base: Option<Value>| -> Vec<(Value, Option<Value>)> {
            let with_flag = |key: &str| {
                base.as_ref().map(|v| {
                    let mut out = v.clone();
                    out[key] = json!(true);
                    out
                })
            };
            vec![
                (
                    json!({"_session_id": sid, "display_only": true}),
                    base.clone(),
                ),
                (
                    json!({"_session_id": sid, "_observation_only": true}),
                    base.clone(),
                ),
                (json!({"_session_id": sid}), with_flag("display_only")),
                (json!({"_session_id": sid}), with_flag("_observation_only")),
            ]
        };

        // Preview-only captures on a fresh session do not enable desktop scroll.
        for (args, structured) in preview_variants(Some(capped_structured())) {
            record_desktop_state(&args, structured.as_ref());
            assert!(!has_capture(&sid), "args={args}, structured={structured:?}");
            assert_eq!(
                require_desktop_state("scroll", &scroll)
                    .unwrap_err()
                    .structured_content
                    .unwrap()["reason"],
                "desktop_never_read"
            );
        }

        // Establish a 2x capped scale, then ensure preview-only captures cannot
        // overwrite it (with another scale or an uncapped capture) or clear it.
        record_desktop_state(&json!({"_session_id": sid}), Some(&capped_structured()));
        let other_capped = json!({
            "screenshot_width": 480,
            "screenshot_height": 270,
            "screenshot_original_width": 1920,
            "screenshot_original_height": 1080,
        });
        let uncapped = json!({
            "screenshot_width": 1920,
            "screenshot_height": 1080,
        });
        for payload in [Some(other_capped), Some(uncapped)] {
            for (args, structured) in preview_variants(payload) {
                record_desktop_state(&args, structured.as_ref());
                assert!(has_scale(&sid), "args={args}, structured={structured:?}");
                let mut click = scroll.clone();
                let _ = map_desktop_args(&mut click);
                assert_eq!(
                    (click["x"].as_f64(), click["y"].as_f64()),
                    (Some(200.0), Some(100.0)),
                    "args={args}, structured={structured:?}"
                );
            }
        }
        for flag in ["display_only", "_observation_only"] {
            record_desktop_state(&json!({"_session_id": sid, flag: true}), None);
            assert!(has_scale(&sid), "flag={flag} cleared existing scale");
        }

        forget_session(&sid);
    }
}

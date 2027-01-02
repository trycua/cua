// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Opt-in single-round-trip post-action verification (`screenshot_after` and
//! `include_tree`).
//!
//! Both flags default to `false`, keep the advertised `ActionResult`
//! `structuredContent` contract unchanged, and delegate observation through the
//! same session's `get_window_state` / `get_desktop_state` handler so snapshot
//! and capture ownership stays in one runtime authority.

use serde_json::{json, Map, Value};

use crate::{
    driver::Session,
    os::Os,
    protocol::{Content, ToolResult},
};

/// Optional boolean flag requesting a post-action screenshot in the same round trip.
pub const SCREENSHOT_AFTER_ARG: &str = "screenshot_after";

/// Optional boolean flag requesting a post-action window accessibility tree in the same round trip.
pub const INCLUDE_TREE_ARG: &str = "include_tree";

/// Action tools that accept [`SCREENSHOT_AFTER_ARG`] and [`INCLUDE_TREE_ARG`].
pub const POST_ACTION_VERIFY_TOOLS: &[&str] = &[
    "click",
    "hover",
    "scroll",
    "drag",
    "type_text",
    "press_key",
    "set_value",
    "set_window_frame",
    "invoke_menu",
];

/// Caller-selected post-action observation flags for one action call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PostActionVerify {
    pub screenshot_after: bool,
    pub include_tree: bool,
}

impl PostActionVerify {
    pub const fn requested(self) -> bool {
        self.screenshot_after || self.include_tree
    }
}

/// Whether `tool` advertises and accepts [`SCREENSHOT_AFTER_ARG`] / [`INCLUDE_TREE_ARG`].
pub fn accepts(tool: &str) -> bool {
    POST_ACTION_VERIFY_TOOLS.contains(&tool)
}

/// JSON schema for [`SCREENSHOT_AFTER_ARG`].
pub fn screenshot_after_schema() -> Value {
    json!({
        "type": "boolean",
        "default": false,
        "description": "Opt-in: capture and attach a post-action screenshot in the same round trip \
                        after a non-error action."
    })
}

/// JSON schema for [`INCLUDE_TREE_ARG`].
pub fn include_tree_schema() -> Value {
    json!({
        "type": "boolean",
        "default": false,
        "description": "Opt-in: read and attach the target window's post-action accessibility tree \
                        in the same round trip after a non-error action."
    })
}

fn invalid_arg(tool: &str, detail: String) -> ToolResult {
    ToolResult::error(format!("{tool}: {detail}"))
        .with_structured(json!({ "code": "invalid_arguments", "tool": tool, "detail": detail }))
}

fn parse_opt_bool(tool: &str, key: &str, value: Option<Value>) -> Result<bool, ToolResult> {
    match value {
        None => Ok(false),
        Some(Value::Bool(flag)) => Ok(flag),
        Some(other) => Err(invalid_arg(
            tool,
            format!("{key} must be a boolean, got {other}"),
        )),
    }
}

/// Rejection detail when a `run_steps` step tries to pass per-step post-action
/// verification flags. Batches own observation through their top-level
/// `observe` parameter rather than silently ignoring per-step flags.
pub(crate) fn reject_in_step_detail(args: &Value) -> Option<String> {
    let fields = args.as_object()?;
    for key in [SCREENSHOT_AFTER_ARG, INCLUDE_TREE_ARG] {
        if fields.contains_key(key) {
            return Some(format!(
                "`{key}` is not supported inside `run_steps` steps; use `run_steps`'s \
                 top-level `observe` parameter (e.g. `observe: {{}}` or \
                 `observe: {{\"include_screenshot\": true}}`) to capture state after the batch"
            ));
        }
    }
    None
}

/// Reject [`SCREENSHOT_AFTER_ARG`] / [`INCLUDE_TREE_ARG`] on internal step
/// dispatch so they can never be silently dropped or leak into strict decoders.
pub(crate) fn reject_in_step(tool: &str, args: &Value) -> Result<(), ToolResult> {
    if let Some(detail) = reject_in_step_detail(args) {
        return Err(invalid_arg(tool, detail));
    }
    Ok(())
}

/// Validate and remove [`SCREENSHOT_AFTER_ARG`] and [`INCLUDE_TREE_ARG`] from
/// `args` before action decoding so `#[serde(deny_unknown_fields)]` inputs see
/// only their native fields.
///
/// Must run after [`crate::action_target::normalize_action_target`] so typed
/// desktop targets (`target: {"kind":"desktop"}`) are rejected with
/// `include_tree: true` while Linux desktop-frame window targets
/// (`scope: "desktop"` + `pid`/`window_id`, rewritten to
/// `coordinate_frame: "desktop"`) are accepted.
pub fn take_from_args(tool: &str, args: &mut Value) -> Result<PostActionVerify, ToolResult> {
    if !accepts(tool) {
        return Ok(PostActionVerify::default());
    }
    let (raw_shot, raw_tree) = match args.as_object_mut() {
        Some(fields) => (
            fields.remove(SCREENSHOT_AFTER_ARG),
            fields.remove(INCLUDE_TREE_ARG),
        ),
        None => (None, None),
    };
    let screenshot_after = parse_opt_bool(tool, SCREENSHOT_AFTER_ARG, raw_shot)?;
    let include_tree = parse_opt_bool(tool, INCLUDE_TREE_ARG, raw_tree)?;
    let desktop_target = args.get("scope").and_then(Value::as_str) == Some("desktop")
        || args.pointer("/target/kind").and_then(Value::as_str) == Some("desktop");
    if include_tree && desktop_target {
        return Err(invalid_arg(
            tool,
            "include_tree requires a window target and cannot be combined with a desktop target"
                .to_owned(),
        ));
    }
    Ok(PostActionVerify {
        screenshot_after,
        include_tree,
    })
}

fn first_text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .find_map(|item| match item {
            Content::Text { text, .. } if !text.trim().is_empty() => Some(text.trim().to_owned()),
            _ => None,
        })
        .unwrap_or_else(|| "observation failed".to_owned())
}

/// Execute the requested post-action observation through the owning `session`
/// and append its text/image content blocks to `result` without altering the
/// closed `ActionResult` `structuredContent`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn attach<B: Os>(
    session: &Session<B>,
    verify: PostActionVerify,
    desktop_scope: bool,
    display_id: &str,
    session_label: Option<&Value>,
    resolved_pid: Option<u32>,
    resolved_window_id: Option<u64>,
    result: &mut ToolResult,
) {
    if !verify.requested() || result.is_error == Some(true) {
        return;
    }

    let mut pid = resolved_pid;
    let mut window_id = resolved_window_id;
    if !desktop_scope && pid.is_none() {
        let os = session.os.clone();
        let exclusions = session.exclusions.clone();
        match crate::desktop_state::spawn_blocking(move || {
            crate::active_context::read(&os, exclusions.as_deref())
        })
        .await
        {
            Ok(Ok(ctx)) => {
                if ctx.excluded {
                    result.content.push(Content::text(
                        "[post_action_verify] observation skipped: active window is excluded",
                    ));
                    return;
                }
                pid = ctx.frontmost_pid;
                window_id = window_id.or(ctx.frontmost_window_id);
            }
            Ok(Err(refusal)) => {
                result.content.push(Content::text(format!(
                    "[post_action_verify] observation unavailable: {refusal}"
                )));
                return;
            }
            Err(_) => {}
        }
    }

    let obs = if desktop_scope {
        let mut obs_args = Map::new();
        obs_args.insert("display_id".to_owned(), json!(display_id));
        if let Some(label) = session_label {
            obs_args.insert("session".to_owned(), label.clone());
        }
        session
            .run_step("get_desktop_state", Value::Object(obs_args))
            .await
    } else if let Some(target_pid) = pid {
        let mut obs_args = Map::new();
        obs_args.insert("pid".to_owned(), json!(target_pid));
        if let Some(wid) = window_id {
            obs_args.insert("window_id".to_owned(), json!(wid));
        }
        obs_args.insert(
            "include_screenshot".to_owned(),
            json!(verify.screenshot_after),
        );
        obs_args.insert(
            "include_accessibility_tree".to_owned(),
            json!(verify.include_tree),
        );
        if let Some(label) = session_label {
            obs_args.insert("session".to_owned(), label.clone());
        }
        session
            .run_step("get_window_state", Value::Object(obs_args))
            .await
    } else if verify.screenshot_after && !verify.include_tree {
        let mut obs_args = Map::new();
        obs_args.insert("display_id".to_owned(), json!(display_id));
        if let Some(label) = session_label {
            obs_args.insert("session".to_owned(), label.clone());
        }
        session
            .run_step("get_desktop_state", Value::Object(obs_args))
            .await
    } else {
        result.content.push(Content::text(
            "[post_action_verify] observation unavailable: no target or frontmost window could be resolved for include_tree",
        ));
        return;
    };

    if obs.is_error == Some(true) {
        let detail = first_text(&obs);
        result.content.push(Content::text(format!(
            "[post_action_verify] observation unavailable: {detail}"
        )));
    } else {
        result.content.extend(obs.content);
    }
}

#[cfg(test)]
#[deny(clippy::await_holding_lock)]
mod tests {
    use super::*;
    use crate::{
        action_record::ActionTransport,
        command::Pixels,
        engine::observe::window::tests::Fake,
        os::DeliveryOutcome,
        restrictions::{PermissionMode, Restrictions},
        snapshot_test_support::Payload,
        window_target::TargetResolver,
        wire::{Bound, ToolDef, Wire},
        Driver,
    };
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    };

    #[test]
    fn defaults_to_off_and_strips_flags_from_args() {
        let mut args = json!({
            "pid": 42,
            "window_id": 7,
            "x": 100,
            "y": 50,
            "width": 800,
            "height": 600,
            "screenshot_after": true,
            "include_tree": false
        });
        let parsed = take_from_args("set_window_frame", &mut args).unwrap();
        assert_eq!(
            parsed,
            PostActionVerify {
                screenshot_after: true,
                include_tree: false,
            }
        );
        assert!(args.get(SCREENSHOT_AFTER_ARG).is_none());
        assert!(args.get(INCLUDE_TREE_ARG).is_none());
        let typed: cua_driver_contract::SetWindowFrameInput =
            serde_json::from_value(args).expect("stripped args deserialize into closed input");
        assert_eq!(typed.pid, 42);
        assert_eq!(typed.window_id, 7);

        let mut untouched = json!({"pid": 42});
        assert_eq!(
            take_from_args("click", &mut untouched).unwrap(),
            PostActionVerify::default()
        );
    }

    #[test]
    fn rejects_non_boolean_values_and_desktop_tree_combination() {
        for bad in [json!(null), json!(1), json!("yes"), json!([])] {
            let mut s = json!({"screenshot_after": bad.clone()});
            let err = take_from_args("click", &mut s).unwrap_err();
            assert_eq!(err.structured_content.unwrap()["code"], "invalid_arguments");

            let mut t = json!({"include_tree": bad});
            let err = take_from_args("click", &mut t).unwrap_err();
            assert_eq!(err.structured_content.unwrap()["code"], "invalid_arguments");
        }

        let mut desktop_tree = json!({
            "scope": "desktop",
            "x": 10,
            "y": 20,
            "include_tree": true
        });
        let err = take_from_args("click", &mut desktop_tree).unwrap_err();
        assert_eq!(err.structured_content.unwrap()["code"], "invalid_arguments");

        let mut typed_desktop_tree = json!({
            "target": {"kind": "desktop"},
            "x": 10,
            "y": 20,
            "include_tree": true
        });
        let err = take_from_args("click", &mut typed_desktop_tree).unwrap_err();
        assert_eq!(err.structured_content.unwrap()["code"], "invalid_arguments");
    }

    type CallLog = Arc<Mutex<Vec<Value>>>;

    fn click_def() -> ToolDef {
        ToolDef {
            name: "click".into(),
            description: "click probe".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pid": {"type": "integer"},
                    "window_id": {"type": "integer"},
                    "element_token": {"type": "string"},
                    "x": {"type": "number"},
                    "y": {"type": "number"},
                    "scope": crate::tool_schema::scope_schema(),
                    "fail": {"type": "boolean"}
                },
                "additionalProperties": false
            }),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: false,
        }
    }

    fn window_state_def() -> ToolDef {
        ToolDef {
            name: "get_window_state".into(),
            description: "window state probe".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pid": {"type": "integer"},
                    "window_id": {"type": "integer"},
                    "include_screenshot": {"type": "boolean"},
                    "include_accessibility_tree": {"type": "boolean"},
                    "max_elements": {"type": "integer"},
                    "since": {"type": ["string", "null"]}
                },
                "additionalProperties": false
            }),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        }
    }

    fn desktop_state_def() -> ToolDef {
        ToolDef {
            name: "get_desktop_state".into(),
            description: "desktop state probe".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "display_id": {"type": "string"}
                },
                "additionalProperties": false
            }),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        }
    }

    fn test_wire() -> (Arc<Wire>, CallLog, CallLog, CallLog, Arc<AtomicBool>) {
        let mut wire = Wire::for_batch_probes();
        let click_calls = Arc::new(Mutex::new(Vec::new()));
        let win_calls = Arc::new(Mutex::new(Vec::new()));
        let desk_calls = Arc::new(Mutex::new(Vec::new()));
        let fail_obs = Arc::new(AtomicBool::new(false));

        let c_log = click_calls.clone();
        wire.register_handler(click_def(), move |args| {
            let c_log = c_log.clone();
            async move {
                c_log.lock().unwrap().push(args.clone());
                if args["fail"] == true {
                    return ToolResult::error("click refused").with_structured(json!({
                        "code": "window_not_found",
                        "effect": "refused",
                        "status": "refused",
                        "refusal": {"code": "window_not_found", "message": "click refused"}
                    }));
                }
                let record =
                    DeliveryOutcome::untargeted(ActionTransport::AgentCursorOverlay).record;
                ToolResult::text("Clicked target.").with_action_record(record)
            }
        });

        let w_log = win_calls.clone();
        let w_fail = fail_obs.clone();
        wire.register_handler(window_state_def(), move |args| {
            let w_log = w_log.clone();
            let w_fail = w_fail.clone();
            async move {
                w_log.lock().unwrap().push(args.clone());
                if w_fail.load(Ordering::Relaxed) {
                    return ToolResult::error("window disappeared after action");
                }
                let mut content = Vec::new();
                if args["include_accessibility_tree"] == true {
                    content.push(Content::text("[s00000001:0] button \"OK\""));
                } else {
                    content.push(Content::text("capture_id: cap_after_1"));
                }
                if args["include_screenshot"] == true {
                    content.push(Content::image_png("cG5n".into()));
                }
                ToolResult {
                    content,
                    is_error: None,
                    structured_content: None,
                    action_record: None,
                }
            }
        });

        let d_log = desk_calls.clone();
        wire.register_handler(desktop_state_def(), move |args| {
            let d_log = d_log.clone();
            async move {
                d_log.lock().unwrap().push(args);
                ToolResult {
                    content: vec![
                        Content::text("desktop capture_id: cap_desk_1"),
                        Content::image_png("ZGVzaw==".into()),
                    ],
                    is_error: None,
                    structured_content: None,
                    action_record: None,
                }
            }
        });

        wire.mode = PermissionMode::Unrestricted;
        wire.register_session_tools();
        (Arc::new(wire), click_calls, win_calls, desk_calls, fail_obs)
    }

    #[tokio::test]
    async fn single_round_trip_attaches_opt_in_observation_and_keeps_closed_action_result() {
        let (wire, click_calls, win_calls, desk_calls, _fail_obs) = test_wire();

        // 1. Default off: zero post-action observations.
        let plain = wire
            .invoke(
                "click",
                json!({"pid": 42, "window_id": 7, "x": 10, "y": 20}),
            )
            .await;
        assert_ne!(plain.is_error, Some(true));
        assert_eq!(win_calls.lock().unwrap().len(), 0);
        assert_eq!(plain.content.len(), 1);

        // 2. Opt-in screenshot_after + include_tree on window action.
        let verified = wire
            .invoke(
                "click",
                json!({
                    "pid": 42,
                    "window_id": 7,
                    "x": 10,
                    "y": 20,
                    "screenshot_after": true,
                    "include_tree": true
                }),
            )
            .await;
        assert_ne!(verified.is_error, Some(true));
        assert!(click_calls.lock().unwrap()[1]
            .get(SCREENSHOT_AFTER_ARG)
            .is_none());
        let w_args = win_calls.lock().unwrap()[0].clone();
        assert_eq!(w_args["pid"], 42);
        assert_eq!(w_args["window_id"], 7);
        assert_eq!(w_args["include_screenshot"], true);
        assert_eq!(w_args["include_accessibility_tree"], true);
        cua_driver_contract::validate_success_output(
            "click",
            verified.structured_content.clone().unwrap(),
        )
        .expect("ActionResult structuredContent remains strictly conforming");
        assert!(verified
            .content
            .iter()
            .any(|c| matches!(c, Content::Image { .. })));
        assert!(verified.content.iter().any(
            |c| matches!(c, Content::Text { text, .. } if text.contains("[s00000001:0] button \"OK\""))
        ));

        // 3. Desktop scope with screenshot_after routes to get_desktop_state.
        let desk = wire
            .invoke(
                "click",
                json!({
                    "scope": "desktop",
                    "x": 10,
                    "y": 20,
                    "screenshot_after": true
                }),
            )
            .await;
        assert_ne!(desk.is_error, Some(true));
        assert_eq!(desk_calls.lock().unwrap().len(), 1);
        assert!(desk
            .content
            .iter()
            .any(|c| matches!(c, Content::Image { .. })));

        // 4. Failed/refused action never triggers post-action observation.
        let failed = wire
            .invoke(
                "click",
                json!({
                    "pid": 42,
                    "window_id": 7,
                    "x": 10,
                    "y": 20,
                    "fail": true,
                    "screenshot_after": true,
                    "include_tree": true
                }),
            )
            .await;
        assert_eq!(failed.is_error, Some(true));
        assert_eq!(win_calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn typed_desktop_target_with_include_tree_is_rejected_after_normalization() {
        let (wire, click_calls, win_calls, desk_calls, _fail_obs) = test_wire();

        let rejected = wire
            .invoke(
                "click",
                json!({
                    "target": {"kind": "desktop"},
                    "x": 10,
                    "y": 20,
                    "include_tree": true
                }),
            )
            .await;
        assert_eq!(rejected.is_error, Some(true));
        assert_eq!(
            rejected.structured_content.unwrap()["code"],
            "invalid_arguments"
        );
        assert_eq!(click_calls.lock().unwrap().len(), 0);
        assert_eq!(win_calls.lock().unwrap().len(), 0);
        assert_eq!(desk_calls.lock().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn desktop_frame_window_target_with_include_tree_follows_platform_normalization() {
        let (wire, click_calls, win_calls, desk_calls, _fail_obs) = test_wire();

        let result = wire
            .invoke(
                "click",
                json!({
                    "scope": "desktop",
                    "pid": 42,
                    "window_id": 7,
                    "x": 10,
                    "y": 20,
                    "include_tree": true
                }),
            )
            .await;

        if crate::action_target::desktop_frame_for_window_supported() {
            assert_ne!(result.is_error, Some(true), "{result:?}");
            assert_eq!(click_calls.lock().unwrap().len(), 1);
            assert_eq!(
                click_calls.lock().unwrap()[0]["coordinate_frame"],
                "desktop"
            );
            assert!(click_calls.lock().unwrap()[0].get("scope").is_none());
            assert_eq!(desk_calls.lock().unwrap().len(), 0);
            assert_eq!(win_calls.lock().unwrap().len(), 1);
            let w_args = win_calls.lock().unwrap()[0].clone();
            assert_eq!(w_args["pid"], 42);
            assert_eq!(w_args["window_id"], 7);
            assert_eq!(w_args["include_screenshot"], false);
            assert_eq!(w_args["include_accessibility_tree"], true);
            assert!(result.content.iter().any(
                |c| matches!(c, Content::Text { text, .. } if text.contains("[s00000001:0] button \"OK\""))
            ));
        } else {
            assert_eq!(result.is_error, Some(true));
            assert_eq!(
                result.structured_content.unwrap()["code"],
                "invalid_action_target"
            );
            assert_eq!(click_calls.lock().unwrap().len(), 0);
        }
    }

    #[tokio::test]
    async fn run_steps_rejects_post_action_verify_flags_instead_of_silently_dropping_them() {
        let (wire, click_calls, win_calls, desk_calls, _fail_obs) = test_wire();

        for step in [
            json!({"tool": "click", "args": {"x": 10, "y": 20, "screenshot_after": true}}),
            json!({"tool": "click", "args": {"x": 10, "y": 20, "include_tree": true}}),
            json!({"tool": "click", "args": {"x": 10, "y": 20, "screenshot_after": false}}),
            json!({"tool": "click", "x": 10, "y": 20, "screenshot_after": true}),
            json!({"click": {"x": 10, "y": 20, "include_tree": true}}),
            json!({"tool": "click", "args": {"x": 10, "y": 20}, "screenshot_after": true}),
        ] {
            let reply = wire
                .invoke(
                    "run_steps",
                    json!({
                        "pid": 42,
                        "window_id": 7,
                        "steps": [step]
                    }),
                )
                .await;
            assert_eq!(reply.is_error, Some(true), "step should fail: {reply:?}");
            let text = first_text(&reply);
            assert!(
                text.contains("observe"),
                "rejection should point caller to run_steps observe parameter, got: {text}"
            );
        }

        assert_eq!(click_calls.lock().unwrap().len(), 0);
        assert_eq!(win_calls.lock().unwrap().len(), 0);
        assert_eq!(desk_calls.lock().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn excluded_frontmost_window_never_falls_back_to_desktop_capture() {
        let os = Fake::<'l'>::default();
        // Fake::<'l'> reports frontmost pid 4 / window_id 9 (KeePassXC).
        let restrictions = Restrictions::parse("excluded_apps: {exclude_pids: [4]}").unwrap();
        let mut driver = Driver::new(os, restrictions);
        let win_calls = Arc::new(Mutex::new(Vec::new()));
        let desk_calls = Arc::new(Mutex::new(Vec::new()));

        let w_log = win_calls.clone();
        driver
            .services
            .register_handler(window_state_def(), move |args| {
                let w_log = w_log.clone();
                async move {
                    w_log.lock().unwrap().push(args);
                    ToolResult::text("should not run")
                }
            });
        let d_log = desk_calls.clone();
        driver
            .services
            .register_handler(desktop_state_def(), move |args| {
                let d_log = d_log.clone();
                async move {
                    d_log.lock().unwrap().push(args);
                    ToolResult {
                        content: vec![Content::image_png("bGVhaw==".into())],
                        is_error: None,
                        structured_content: None,
                        action_record: None,
                    }
                }
            });

        let session = Arc::new(driver).session(Default::default());
        let mut reply = ToolResult::text("Pressed key.");
        attach(
            &session,
            PostActionVerify {
                screenshot_after: true,
                include_tree: false,
            },
            false,
            "primary",
            None,
            None,
            None,
            &mut reply,
        )
        .await;

        assert_ne!(reply.is_error, Some(true), "{reply:?}");
        assert_eq!(win_calls.lock().unwrap().len(), 0);
        assert_eq!(
            desk_calls.lock().unwrap().len(),
            0,
            "excluded active window must never fall back to get_desktop_state"
        );
        assert!(
            !reply
                .content
                .iter()
                .any(|c| matches!(c, Content::Image { .. })),
            "desktop screenshot must be withheld"
        );
        assert!(reply.content.iter().any(|c| matches!(
            c,
            Content::Text { text, .. }
                if text.contains("[post_action_verify] observation skipped: active window is excluded")
        )));
    }

    #[tokio::test]
    async fn element_token_targeting_preserves_window_id_in_resolver_and_verification() {
        // 1. Direct TargetResolver::resolve test: token-only and pid+token both preserve window_id.
        let rows = crate::observations::Observations::default();
        let snap = rows.publish(42, 77, Payload(vec![1]));
        let token = crate::element_token::token_for(snap, 0);
        let resolver = TargetResolver {
            token_owner: true,
            ..TargetResolver::new(|_| Vec::new())
        };

        let mut token_only = json!({"element_token": token});
        resolver
            .resolve(&mut token_only, &rows, false)
            .await
            .unwrap();
        assert_eq!(token_only["pid"], 42);
        assert_eq!(token_only["window_id"], 77);

        let mut pid_and_token = json!({"pid": 42, "element_token": token});
        resolver
            .resolve(&mut pid_and_token, &rows, false)
            .await
            .unwrap();
        assert_eq!(pid_and_token["pid"], 42);
        assert_eq!(pid_and_token["window_id"], 77);

        // 2. End-to-end session dispatch test: post-action verification targets exact window_id.
        let os = Fake::<'l'>::default();
        let mut driver = Driver::new(os, Restrictions::default());
        let win_calls = Arc::new(Mutex::new(Vec::new()));
        driver.services.register_handler(click_def(), |_| async {
            let record = DeliveryOutcome::untargeted(ActionTransport::AgentCursorOverlay).record;
            ToolResult::text("Clicked element.").with_action_record(record)
        });
        let w_log = win_calls.clone();
        driver
            .services
            .register_handler(window_state_def(), move |args| {
                let w_log = w_log.clone();
                async move {
                    w_log.lock().unwrap().push(args);
                    ToolResult::text("[s00000002:0] button \"Done\"")
                }
            });

        let session = Arc::new(driver).session(Default::default());
        let session_snap = session.snapshots.rows.publish(42, 88, Payload(vec![1]));
        let session_token = crate::element_token::token_for(session_snap, 0);

        let reply = session
            .invoke(
                "click",
                json!({
                    "element_token": session_token,
                    "screenshot_after": true,
                    "include_tree": true
                }),
                Pixels::Screenshot,
                false,
            )
            .await;

        assert_ne!(reply.is_error, Some(true), "{reply:?}");
        assert_eq!(win_calls.lock().unwrap().len(), 1);
        let w_args = win_calls.lock().unwrap()[0].clone();
        assert_eq!(w_args["pid"], 42);
        assert_eq!(w_args["window_id"], 88);
        assert_eq!(w_args["include_screenshot"], true);
        assert_eq!(w_args["include_accessibility_tree"], true);
    }

    #[tokio::test]
    async fn observation_error_preserves_action_success_and_appends_note() {
        let (wire, _click_calls, win_calls, _desk_calls, fail_obs) = test_wire();
        fail_obs.store(true, Ordering::Relaxed);

        let reply = wire
            .invoke(
                "click",
                json!({
                    "pid": 42,
                    "window_id": 7,
                    "x": 10,
                    "y": 20,
                    "screenshot_after": true
                }),
            )
            .await;

        assert_ne!(reply.is_error, Some(true));
        assert_eq!(win_calls.lock().unwrap().len(), 1);
        assert!(reply.content.iter().any(|c| matches!(
            c,
            Content::Text { text, .. }
                if text.contains("[post_action_verify] observation unavailable: window disappeared after action")
        )));
    }

    #[tokio::test]
    async fn include_tree_alone_and_string_scalar_coercion_work_end_to_end() {
        let (wire, _click_calls, win_calls, _desk_calls, _fail_obs) = test_wire();

        // 1. include_tree: true alone (screenshot_after defaults to false).
        let tree_only = wire
            .invoke(
                "click",
                json!({
                    "pid": 42,
                    "window_id": 7,
                    "x": 10,
                    "y": 20,
                    "include_tree": true
                }),
            )
            .await;
        assert_ne!(tree_only.is_error, Some(true));
        let first_obs = win_calls.lock().unwrap()[0].clone();
        assert_eq!(first_obs["include_screenshot"], false);
        assert_eq!(first_obs["include_accessibility_tree"], true);
        assert!(!tree_only
            .content
            .iter()
            .any(|c| matches!(c, Content::Image { .. })));
        assert!(tree_only.content.iter().any(
            |c| matches!(c, Content::Text { text, .. } if text.contains("[s00000001:0] button \"OK\""))
        ));

        // 2. String scalar coercion: "screenshot_after": "true", "include_tree": "true".
        let coerced = wire
            .invoke(
                "click",
                json!({
                    "pid": 42,
                    "window_id": 7,
                    "x": 10,
                    "y": 20,
                    "screenshot_after": "true",
                    "include_tree": "true"
                }),
            )
            .await;
        assert_ne!(coerced.is_error, Some(true), "{coerced:?}");
        let second_obs = win_calls.lock().unwrap()[1].clone();
        assert_eq!(second_obs["include_screenshot"], true);
        assert_eq!(second_obs["include_accessibility_tree"], true);
        assert!(coerced
            .content
            .iter()
            .any(|c| matches!(c, Content::Image { .. })));
        assert!(coerced.content.iter().any(
            |c| matches!(c, Content::Text { text, .. } if text.contains("[s00000001:0] button \"OK\""))
        ));
    }
}

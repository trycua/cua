// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Opt-in single-round-trip post-action verification (`screenshot_after` and
//! `include_tree`).
//!
//! Both flags default to `false`, keep the advertised `ActionResult`
//! `structuredContent` contract unchanged, and delegate observation through the
//! same session's `get_window_state` / `get_desktop_state` handler so snapshot
//! and capture ownership stays in one runtime authority.

use serde_json::{json, Value};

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
        Some(Value::String(text)) if text.trim().eq_ignore_ascii_case("true") => Ok(true),
        Some(Value::String(text)) if text.trim().eq_ignore_ascii_case("false") => Ok(false),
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
    if include_tree && (args["scope"] == "desktop" || args["target"]["kind"] == "desktop") {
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

fn nonempty_text(item: &Content) -> Option<&str> {
    match item {
        Content::Text { text, .. } if !text.trim().is_empty() => Some(text),
        _ => None,
    }
}

fn first_text(result: &ToolResult) -> &str {
    result
        .content
        .iter()
        .find_map(nonempty_text)
        .map(str::trim)
        .unwrap_or("observation failed")
}

fn append(result: &mut ToolResult, item: Content) {
    if let (Some(Value::Object(fields)), Some(text)) =
        (&mut result.structured_content, nonempty_text(&item))
    {
        match fields.get_mut("summary") {
            Some(Value::String(summary)) if !summary.trim().is_empty() => {
                summary.push('\n');
                summary.push_str(text);
            }
            _ => {
                fields.insert("summary".into(), text.into());
            }
        }
    }
    result.content.push(item);
}

fn unavailable(result: &mut ToolResult, detail: impl std::fmt::Display) {
    append(
        result,
        Content::text(format!(
            "[post_action_verify] observation unavailable: {detail}"
        )),
    );
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn attach<B: Os>(
    session: &Session<B>,
    verify: PostActionVerify,
    desktop_scope: bool,
    display_id: &str,
    session_label: Option<&str>,
    resolved_pid: Option<u32>,
    resolved_window_id: Option<u64>,
    result: &mut ToolResult,
) {
    if !verify.requested() || result.is_error == Some(true) {
        return;
    }

    let pid = match (resolved_pid, resolved_window_id) {
        _ if desktop_scope => None,
        (Some(pid), _) => Some(pid),
        (None, Some(wid)) => {
            let os = session.os.clone();
            match crate::desktop_state::spawn_blocking(move || os.window_owner(wid)).await {
                Ok(Some(owner)) if owner != 0 => Some(owner),
                _ => {
                    return unavailable(
                        result,
                        format_args!("could not resolve owning pid for window_id {wid}"),
                    )
                }
            }
        }
        (None, None) if verify.screenshot_after && !verify.include_tree => None,
        (None, None) => {
            return unavailable(
                result,
                "no target window could be resolved for include_tree",
            )
        }
    };
    let (tool, mut args) = if let Some(pid) = pid {
        let mut args = json!({
            "pid": pid,
            "include_screenshot": verify.screenshot_after,
            "include_accessibility_tree": verify.include_tree,
        });
        if let Some(id) = resolved_window_id {
            args["window_id"] = id.into();
        }
        ("get_window_state", args)
    } else {
        ("get_desktop_state", json!({"display_id": display_id}))
    };
    if let Some(label) = session_label {
        args["session"] = label.into();
    }
    let obs = session.run_step(tool, args, false).await;
    if obs.is_error == Some(true) {
        unavailable(result, first_text(&obs));
    } else {
        for item in obs.content {
            append(result, item);
        }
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
        screen_lock::{admit, LockScope, LockState},
        snapshot_test_support::Payload,
        wire::{Bound, Operation, Services, Wire},
        Driver, Restrictions,
    };
    use cua_driver_contract::Platform;
    use std::sync::{Arc, Mutex};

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

    type CallLog = Arc<Mutex<Vec<Value>>>;

    const TREE: &str = "[s00000001:0] button \"OK\"";

    fn action(text: &str) -> ToolResult {
        let record = DeliveryOutcome::untargeted(ActionTransport::AgentCursorOverlay).record;
        ToolResult::text(text).with_action_record(record)
    }

    fn register_native(services: &mut Services, op: Operation, platform: Platform) {
        services.operations.insert(op.name().into(), op);
        services.describe(op.definition(platform));
    }

    fn window_observer(services: &mut Services) -> CallLog {
        let calls = CallLog::default();
        let log = calls.clone();
        services.register_handler(Operation::Window.definition(Platform::Linux), move |args| {
            log.lock().unwrap().push(args.clone());
            async move {
                let mut result = ToolResult::default();
                if args["include_accessibility_tree"] == true {
                    result.content.push(Content::text(TREE));
                }
                if args["include_screenshot"] == true {
                    result
                        .content
                        .push(Content::text("capture_id: cap_after_1"));
                    result.content.push(Content::image_png("cG5n".into()));
                }
                result
            }
        });
        calls
    }

    fn test_wire() -> (Wire, CallLog, CallLog, CallLog) {
        let mut wire = Wire::build(Fake::<'l'>::default());
        let click_calls = CallLog::default();
        let desk_calls = CallLog::default();

        let log = click_calls.clone();
        wire.register_handler(Operation::Click.definition(Platform::Linux), move |args| {
            log.lock().unwrap().push(args);
            async { action("Clicked target.") }
        });
        wire.register_handler(Operation::Hover.definition(Platform::Linux), |_| async {
            action("Moved cursor.")
        });
        let win_calls = window_observer(&mut wire);
        let log = desk_calls.clone();
        wire.register_handler(
            Operation::Desktop.definition(Platform::Linux),
            move |args| {
                log.lock().unwrap().push(args);
                async {
                    ToolResult {
                        content: vec![
                            Content::text("desktop capture_id: cap_desk_1"),
                            Content::image_png("ZGVzaw==".into()),
                        ],
                        ..Default::default()
                    }
                }
            },
        );
        wire.register_session_tools();
        (wire, click_calls, win_calls, desk_calls)
    }

    fn has_image(result: &ToolResult) -> bool {
        result
            .content
            .iter()
            .any(|c| matches!(c, Content::Image { .. }))
    }

    fn checked_summary<'a>(tool: &str, result: &'a ToolResult) -> &'a str {
        assert_ne!(result.is_error, Some(true), "{result:?}");
        let structured = result.structured_content.as_ref().unwrap();
        assert!(cua_driver_contract::validate_success_output(tool, structured.clone()).unwrap());
        let text = result
            .content
            .iter()
            .filter_map(nonempty_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(structured["summary"], text);
        structured["summary"].as_str().unwrap()
    }

    fn assert_unavailable(tool: &str, result: &ToolResult, reason: &str) {
        let summary = checked_summary(tool, result);
        assert!(!has_image(result));
        let Some(Content::Text { text, .. }) = result.content.last() else {
            panic!("missing observation note: {result:?}");
        };
        assert!(
            text.starts_with("[post_action_verify] observation unavailable: "),
            "{text}"
        );
        assert!(text.contains(reason), "{text}");
        assert!(summary.ends_with(text));
    }

    #[tokio::test]
    async fn click_observes_only_the_requested_blocks_and_preserves_the_action_summary() {
        let (wire, clicks, windows, desktops) = test_wire();
        let target = json!({"pid": 42, "window_id": 7, "x": 10, "y": 20, "session": "editor"});
        for (flags, screenshot, tree) in [
            (json!({}), false, false),
            (
                json!({"screenshot_after": "false", "include_tree": " FaLsE "}),
                false,
                false,
            ),
            (json!({"include_tree": true}), false, true),
            (json!({"screenshot_after": "true"}), true, false),
            (
                json!({"screenshot_after": true, "include_tree": true}),
                true,
                true,
            ),
            (
                json!({"screenshot_after": "true", "include_tree": " TRUE "}),
                true,
                true,
            ),
        ] {
            let mut args = target.clone();
            args.as_object_mut()
                .unwrap()
                .extend(flags.as_object().unwrap().clone());
            let result = wire.invoke("click", args).await;
            let summary = checked_summary("click", &result);
            assert!(summary.starts_with("Clicked target."));
            assert_eq!(summary.contains(TREE), tree);
            assert_eq!(summary.contains("capture_id: cap_after_1"), screenshot);
            assert_eq!(has_image(&result), screenshot);
            assert_eq!(clicks.lock().unwrap().pop().as_ref(), Some(&target));
            let expected = (screenshot || tree).then(|| {
                json!({
                    "pid": 42, "window_id": 7, "session": "editor",
                    "include_screenshot": screenshot, "include_accessibility_tree": tree
                })
            });
            assert_eq!(windows.lock().unwrap().pop(), expected);
            assert!(windows.lock().unwrap().is_empty());
        }
        assert!(desktops.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn malformed_flags_and_desktop_trees_are_rejected_before_input() {
        let (wire, clicks, windows, desktops) = test_wire();
        for key in [SCREENSHOT_AFTER_ARG, INCLUDE_TREE_ARG] {
            for value in [json!(null), json!(1), json!("yes"), json!([]), json!({})] {
                let mut args = json!({"pid": 42, "window_id": 7, "x": 10, "y": 20});
                args[key] = value;
                let reply = wire.invoke("click", args).await;
                assert_eq!(reply.is_error, Some(true), "{reply:?}");
                assert_eq!(
                    reply.structured_content.unwrap()["code"],
                    "invalid_arguments"
                );
            }
        }
        for mut args in [
            json!({"scope": "desktop", "x": 10, "y": 20}),
            json!({"target": {"kind": "desktop"}, "x": 10, "y": 20}),
        ] {
            args["include_tree"] = true.into();
            let reply = wire.invoke("click", args).await;
            assert_eq!(reply.is_error, Some(true), "{reply:?}");
            assert_eq!(
                reply.structured_content.unwrap()["code"],
                "invalid_arguments"
            );
        }
        assert!(clicks.lock().unwrap().is_empty());
        assert!(windows.lock().unwrap().is_empty());
        assert!(desktops.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn desktop_screenshot_keeps_the_requested_display_and_session() {
        let (wire, _, windows, desktops) = test_wire();
        let args = json!({
            "target": {"kind": "desktop", "display_id": "external"},
            "session": "monitor", "x": 10, "y": 20, "screenshot_after": true
        });
        let result = wire.invoke("click", args).await;
        assert_eq!(
            checked_summary("click", &result),
            "Clicked target.\ndesktop capture_id: cap_desk_1"
        );
        assert!(has_image(&result));
        assert_eq!(
            *desktops.lock().unwrap(),
            [json!({"display_id": "external", "session": "monitor"})]
        );
        assert!(windows.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn refused_action_skips_observation() {
        let (mut wire, _, windows, desktops) = test_wire();
        wire.register_handler(Operation::Click.definition(Platform::Linux), |_| async {
            ToolResult::error("click refused")
        });
        let args = json!({
            "pid": 42, "window_id": 7, "x": 10, "y": 20,
            "screenshot_after": true, "include_tree": true
        });
        let result = wire.invoke("click", args).await;
        assert_eq!(result.is_error, Some(true));
        assert_eq!(first_text(&result), "click refused");
        assert!(windows.lock().unwrap().is_empty());
        assert!(desktops.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn desktop_frame_window_target_with_include_tree_follows_platform_normalization() {
        let (wire, click_calls, win_calls, desk_calls) = test_wire();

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
            assert!(checked_summary("click", &result).ends_with(TREE));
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
        let (wire, click_calls, win_calls, desk_calls) = test_wire();

        for step in [
            json!({"tool": "click", "args": {"x": 10, "y": 20, "screenshot_after": true}}),
            json!({"tool": "click", "args": {"x": 10, "y": 20, "include_tree": true}}),
            json!({"tool": "click", "args": {"x": 10, "y": 20, "screenshot_after": false}}),
            json!({"tool": "click", "x": 10, "y": 20, "screenshot_after": true}),
            json!({"tool": "click", "x": 10, "y": 20, "screenshot_after": null}),
            json!({"tool": "click", "x": 10, "y": 20, "include_tree": {}}),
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
    async fn observation_error_preserves_action_success_and_appends_note() {
        let (mut wire, ..) = test_wire();
        wire.register_handler(Operation::Window.definition(Platform::Linux), |_| async {
            ToolResult::error("window disappeared after action")
        });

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

        assert_unavailable("click", &reply, "window disappeared after action");
    }

    #[tokio::test]
    async fn observation_text_can_supply_a_missing_action_summary() {
        let (mut wire, ..) = test_wire();
        wire.register_handler(Operation::Click.definition(Platform::Linux), |_| async {
            action("")
        });
        wire.register_handler(Operation::Window.definition(Platform::Linux), |_| async {
            ToolResult {
                content: vec![
                    Content::text("  "),
                    Content::text(TREE),
                    Content::text("\n"),
                ],
                ..Default::default()
            }
        });
        let args = json!({"pid": 42, "window_id": 7, "x": 1, "y": 2, "include_tree": true});
        let result = wire.invoke("click", args).await;
        assert_ne!(result.is_error, Some(true), "{result:?}");
        assert_eq!(result.structured_content.unwrap()["summary"], TREE);
    }

    #[tokio::test]
    async fn native_click_returns_the_window_tree_and_image_in_one_call() {
        let os = Fake::<'l'>::default();
        let driver =
            crate::engine::act::tests::with_tools(&os, &[Operation::Click, Operation::Window]);
        let session = driver.session(Default::default());
        let args = json!({
            "pid": 4, "window_id": 9, "x": 1, "y": 2,
            "include_tree": true, "screenshot_after": true
        });
        let reply = session
            .invoke("click", args, Pixels::Screenshot, false)
            .await;
        let summary = checked_summary("click", &reply);
        assert!(summary.contains("button \"OK\""), "{summary}");
        assert!(has_image(&reply));
    }

    #[tokio::test]
    async fn token_verification_targets_the_snapshot_window_without_changing_action_args() {
        for native in [false, true] {
            let mut driver = Driver::new(Fake::<'M'>::default(), Default::default());
            driver.services.prompt_probe = Some(Arc::new(|target| {
                assert!(target.window_id.is_none());
                Ok(())
            }));
            if native {
                register_native(&mut driver.services, Operation::Click, Platform::Macos);
            } else {
                driver.services.register_handler(
                    Operation::Click.definition(Platform::Macos),
                    |args| async move {
                        assert!(args.get("window_id").is_none());
                        action("Clicked element.")
                    },
                );
            }
            let windows = window_observer(&mut driver.services);
            let session = Arc::new(driver).session(Default::default());
            let snap = session.snapshots.rows.publish(42, 88, Payload(vec![1]));
            let token = crate::element_token::token_for(snap, 0);

            for mut args in [
                json!({"element_token": token}),
                json!({"pid": 42, "element_token": token}),
            ] {
                let plain = session
                    .invoke("click", args.clone(), Pixels::Screenshot, false)
                    .await;
                assert_ne!(plain.is_error, Some(true), "{plain:?}");
                assert!(windows.lock().unwrap().is_empty());

                args["include_tree"] = true.into();
                let reply = session
                    .invoke("click", args, Pixels::Screenshot, false)
                    .await;
                assert_ne!(reply.is_error, Some(true), "{reply:?}");
                assert_eq!(
                    windows.lock().unwrap().pop(),
                    Some(json!({
                        "pid": 42, "window_id": 88,
                        "include_screenshot": false, "include_accessibility_tree": true
                    }))
                );
            }
            if !native {
                let args = json!({"pid": 43, "element_token": token, "include_tree": true});
                let reply = session
                    .invoke("click", args, Pixels::Screenshot, false)
                    .await;
                assert_ne!(reply.is_error, Some(true), "{reply:?}");
                let read = windows.lock().unwrap().pop().unwrap();
                assert_eq!(read["pid"], 43);
                assert!(read.get("window_id").is_none());
            }
        }
    }

    #[tokio::test]
    async fn menu_and_pid_only_input_observe_their_respective_resolved_windows() {
        let mut wire = Wire::build(Fake::<'M'>::default());
        register_native(&mut wire, Operation::Menu, Platform::Macos);
        register_native(&mut wire, Operation::PressKey, Platform::Macos);
        let windows = window_observer(&mut wire);
        let reply = wire
            .invoke(
                "invoke_menu",
                json!({
                    "pid": 4, "path": ["File", "Save"], "include_tree": true
                }),
            )
            .await;
        assert_ne!(reply.is_error, Some(true), "{reply:?}");
        assert_eq!(windows.lock().unwrap()[0]["window_id"], 8_675_434);

        let key = wire
            .invoke(
                "press_key",
                json!({"pid": 4, "key": "return", "include_tree": true}),
            )
            .await;
        assert_ne!(key.is_error, Some(true), "{key:?}");
        assert_eq!(windows.lock().unwrap()[1]["window_id"], 9);
        let summary = checked_summary("press_key", &key);
        assert!(summary.contains("resolved to window 9"), "{summary}");
        assert!(summary.ends_with(TREE), "{summary}");
    }

    #[tokio::test]
    async fn menu_verification_follows_the_window_resolved_after_consent() {
        use crate::{
            engine::observe::window::tests::MENU_WINDOW,
            wire::{ConsentAction, ConsentRequest, ProtectedConsentProvider, ProviderDecision},
        };

        struct SwitchWindow;

        #[async_trait::async_trait]
        impl ProtectedConsentProvider for SwitchWindow {
            fn provider_id(&self) -> &'static str {
                "test.host"
            }

            async fn request_consent(
                &self,
                request: &ConsentRequest,
            ) -> Result<ProviderDecision, String> {
                assert_eq!(request.operation, "invoke_menu");
                MENU_WINDOW.with(|window| window.set(9));
                Ok(ProviderDecision {
                    action: ConsentAction::Accept,
                    request_digest: request.request_digest.clone(),
                })
            }
        }

        let mut wire = Wire::build(Fake::<'M'>::default());
        wire.provider = Some(Arc::new(SwitchWindow));
        wire.narrow(&Restrictions::parse("rules: [{tool: invoke_menu, decision: ask}]").unwrap());
        register_native(&mut wire, Operation::Menu, Platform::Macos);
        let windows = window_observer(&mut wire);
        let args = json!({"pid": 4, "path": ["File", "Save"], "include_tree": true});
        let reply = MENU_WINDOW
            .scope(
                std::cell::Cell::new(8_675_434),
                wire.invoke("invoke_menu", args),
            )
            .await;
        assert!(checked_summary("invoke_menu", &reply).ends_with(TREE));
        let reads = windows.lock().unwrap();
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0]["window_id"], 9);
    }

    #[tokio::test]
    async fn window_only_keyboard_verification_requires_a_known_owner() {
        let (mut wire, _, windows, desktops) = test_wire();
        register_native(&mut wire, Operation::PressKey, Platform::Linux);
        let press = |id| {
            wire.invoke(
                "press_key",
                json!({
                    "window_id": id, "key": "return", "screenshot_after": true
                }),
            )
        };
        let known = press(9).await;
        assert_ne!(known.is_error, Some(true), "{known:?}");
        assert_eq!(windows.lock().unwrap()[0]["pid"], 4);
        assert_eq!(windows.lock().unwrap()[0]["window_id"], 9);

        let unknown = press(10).await;
        assert_unavailable(
            "press_key",
            &unknown,
            "could not resolve owning pid for window_id 10",
        );
        assert_eq!(windows.lock().unwrap().len(), 1);
        assert!(desktops.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn untargeted_hover_can_observe_only_a_desktop_screenshot() {
        let (wire, _, windows, desktops) = test_wire();
        let hover = |tree| {
            let args = json!({
                "x": 1, "y": 2, "session": "", "screenshot_after": true, "include_tree": tree
            });
            wire.invoke("hover", args)
        };
        let screenshot = hover(false).await;
        assert_ne!(screenshot.is_error, Some(true), "{screenshot:?}");
        assert!(has_image(&screenshot));
        let tree = hover(true).await;
        assert_unavailable(
            "hover",
            &tree,
            "no target window could be resolved for include_tree",
        );
        assert_eq!(*desktops.lock().unwrap(), [json!({"display_id":"primary"})]);
        assert!(windows.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn window_observation_requires_read_permission_and_enforceable_exclusions() {
        for (policy, reason) in [
            ("allow: [click]", "tool 'get_window_state' denied by policy"),
            (
                "excluded_apps: {exclude_pids: [99]}",
                "cannot guarantee application exclusion",
            ),
        ] {
            let (mut wire, clicks, windows, desktops) = test_wire();
            wire.narrow(&Restrictions::parse(policy).unwrap());
            let args = json!({
                "pid": 4, "window_id": 9, "x": 1, "y": 2,
                "screenshot_after": true, "include_tree": true
            });
            let result = wire.invoke("click", args).await;
            assert_unavailable("click", &result, reason);
            assert_eq!(clicks.lock().unwrap().len(), 1);
            assert!(windows.lock().unwrap().is_empty());
            assert!(desktops.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn desktop_observation_reports_a_filtered_native_reader_refusal() {
        let mut reader = Wire::build(Fake::<'l'>::default());
        register_native(&mut reader, Operation::Desktop, Platform::Linux);
        reader.narrow(&Restrictions::parse("excluded_apps: {exclude_pids: [4]}").unwrap());
        let reader = Arc::new(reader);
        let (mut wire, _, windows, _) = test_wire();
        wire.register_handler(
            Operation::Desktop.definition(Platform::Linux),
            move |args| {
                let reader = reader.clone();
                async move { reader.invoke("get_desktop_state", args).await }
            },
        );
        let result = wire
            .invoke("hover", json!({"x": 1, "y": 2, "screenshot_after": true}))
            .await;
        assert_unavailable("hover", &result, "Filtered display capture is unavailable");
        assert!(windows.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn exclusions_refuse_an_untargeted_action_before_any_observation() {
        let (mut wire, clicks, windows, desktops) = test_wire();
        wire.narrow(&Restrictions::parse("excluded_apps: {exclude_pids: [4]}").unwrap());
        let reply = wire
            .invoke(
                "click",
                json!({
                    "scope": "desktop", "x": 1, "y": 2, "screenshot_after": true
                }),
            )
            .await;
        assert_eq!(reply.is_error, Some(true));
        assert_eq!(reply.structured_content.unwrap()["reason"], "app_excluded");
        assert!(clicks.lock().unwrap().is_empty());
        assert!(windows.lock().unwrap().is_empty());
        assert!(desktops.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn locked_screen_withholds_window_and_desktop_observations() {
        let (mut wire, _, windows, desktops) = test_wire();
        wire.lock_probe = Some(Arc::new(|scope| {
            let state = if *scope == LockScope::Capture {
                LockState::Locked("fixture locked".into())
            } else {
                LockState::Unlocked
            };
            admit(*scope, &state, None).map_err(crate::os::Refusal::from)
        }));
        for args in [
            json!({"pid":4, "window_id":9, "x":1, "y":2, "screenshot_after":true}),
            json!({"scope":"desktop", "x":1, "y":2, "screenshot_after":true}),
        ] {
            let result = wire.invoke("click", args).await;
            assert_unavailable("click", &result, "screen_locked");
        }
        assert!(windows.lock().unwrap().is_empty());
        assert!(desktops.lock().unwrap().is_empty());
    }
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.
// Recovery at the shared dispatch seam; no native app launch or user input.
use cua_driver_core::{
    launch_guard::{CDP_DEBUGGING_PORT_LAUNCH_REFUSAL, REMOTE_DEBUGGING_LAUNCH_REFUSAL},
    protocol::{Content, ToolResult},
    recovery_hint::{annotate, Seed},
};
use serde_json::json;

#[test]
fn cold_launch_needs_a_read_only_recovery_step() {
    let mut result = ToolResult::text("Launched Example (pid 4242) in background.")
        .with_structured(json!({"pid":4242,"name":"Example","windows":[],"launch_state":{"requested":true,"process_running":true,"window_ready":false}}));
    annotate(
        "launch_app",
        &Seed::from_args(&json!({"name":"Example","session":"probe"})),
        &mut result,
    );
    let data = result.structured_content.unwrap();
    assert!(
        data["hint"].as_str().is_some(),
        "not-ready launch has no recovery hint: {data}"
    );
    assert_eq!(data["next_call"]["tool"], "list_windows");
    assert_eq!(data["next_call"]["arguments"]["pid"], 4242);
}

#[test]
fn rejected_debugging_flags_need_structured_guidance_without_automatic_consent() {
    let mut result = ToolResult::error(REMOTE_DEBUGGING_LAUNCH_REFUSAL);
    annotate(
        "launch_app",
        &Seed::from_args(
            &json!({"bundle_id":"com.google.Chrome","additional_arguments":["--remote-debugging-port=9222"]}),
        ),
        &mut result,
    );
    let data = result
        .structured_content
        .expect("debugging refusal has no structured code or recovery guidance");
    assert_eq!(data["code"], "invalid_arguments");
    assert!(data["hint"]
        .as_str()
        .is_some_and(|hint| hint.contains("browser_prepare")));
    assert!(
        data.get("next_call").is_none(),
        "profile consent must not be invented by recovery"
    );
}

#[test]
fn ready_launch_control_does_not_gain_recovery() {
    let mut result = ToolResult::text("Launched Example").with_structured(json!({"pid":4242,"windows":[{"window_id":7}],"launch_state":{"requested":true,"process_running":true,"window_ready":true}}));
    let before = result.structured_content.clone();
    annotate("launch_app", &Seed::default(), &mut result);
    assert_eq!(result.structured_content, before);
}

#[test]
fn windows_and_linux_running_shape_gets_the_same_read_only_route() {
    let mut result = ToolResult::text("Started Example")
        .with_structured(json!({"pid":4242,"running":true,"windows":[]}));
    annotate(
        "launch_app",
        &Seed::from_args(&json!({"session":"probe"})),
        &mut result,
    );
    let data = result.structured_content.unwrap();
    assert!(data["hint"].as_str().unwrap().contains("list_apps"));
    assert_eq!(
        data["next_call"],
        json!({"tool":"list_windows","arguments":{"pid":4242,"session":"probe"}})
    );
    assert!(
        data["hint"].as_str().unwrap().chars().count()
            <= cua_driver_core::recovery_hint::MAX_HINT_CHARS
    );
    assert!(
        matches!(&result.content[0], Content::Text {text,..} if text.contains("Next: ") && text.contains("list_windows"))
    );
}

#[test]
fn incomplete_or_failed_launches_do_not_invent_a_process_to_poll() {
    for payload in [
        json!({"pid":null,"running":true,"windows":[]}),
        json!({"pid":0,"running":true,"windows":[]}),
        json!({"pid":-1,"running":true,"windows":[]}),
        json!({"pid":"4242","running":true,"windows":[]}),
        json!({"pid":4242,"running":false,"windows":[]}),
        json!({"pid":4242,"windows":[]}),
        json!({"pid":4242,"running":true}),
        json!({"pid":4242,"running":true,"windows":[{"window_id":7}]}),
        json!({"pid":4242,"windows":[],"launch_state":{"process_running":true,"window_ready":true}}),
    ] {
        let mut result = ToolResult::text("Launch").with_structured(payload.clone());
        annotate(
            "launch_app",
            &Seed::from_args(&json!({"pid":9999})),
            &mut result,
        );
        assert_eq!(
            result.structured_content.as_ref(),
            Some(&payload),
            "{payload}"
        );
    }
    let payload = json!({"pid":4242,"running":true,"windows":[],"code":"unhandled_failure"});
    let mut result = ToolResult::error("Launch failed").with_structured(payload.clone());
    annotate("launch_app", &Seed::default(), &mut result);
    assert_eq!(result.structured_content, Some(payload));
}

#[test]
fn launch_recovery_keeps_producer_hints_and_is_idempotent() {
    let payload = json!({"pid":4242,"running":true,"windows":[],"hint":"Producer guidance","next_call":{"tool":"list_apps","arguments":{}}});
    let mut result = ToolResult::text("Launch").with_structured(payload);
    annotate("launch_app", &Seed::default(), &mut result);
    let first = serde_json::to_value(&result).unwrap();
    annotate("launch_app", &Seed::default(), &mut result);
    assert_eq!(serde_json::to_value(&result).unwrap(), first);
    let data = result.structured_content.unwrap();
    assert_eq!(data["hint"], "Producer guidance");
    assert_eq!(data["next_call"]["tool"], "list_apps");
}

#[test]
fn legacy_debugging_parameter_and_flags_share_guidance_without_replaying_launch() {
    for message in [
        REMOTE_DEBUGGING_LAUNCH_REFUSAL,
        CDP_DEBUGGING_PORT_LAUNCH_REFUSAL,
    ] {
        let mut result = ToolResult::error(message);
        annotate("launch_app", &Seed::default(), &mut result);
        let first = serde_json::to_value(&result).unwrap();
        annotate("launch_app", &Seed::default(), &mut result);
        assert_eq!(serde_json::to_value(&result).unwrap(), first);
        assert_eq!(result.is_error, Some(true));
        let data = result.structured_content.unwrap();
        assert_eq!(data["code"], "invalid_arguments");
        let hint = data["hint"].as_str().unwrap();
        assert!(
            hint.contains("existing_profile")
                && hint.contains("isolated_new")
                && hint.contains("approval")
        );
        assert!(hint.chars().count() <= cua_driver_core::recovery_hint::MAX_HINT_CHARS);
        assert!(data.get("next_call").is_none());
    }
    let mut other = ToolResult::error(REMOTE_DEBUGGING_LAUNCH_REFUSAL);
    annotate("click", &Seed::default(), &mut other);
    assert!(other.structured_content.is_none());
    let mut unrelated = ToolResult::error("Failed to launch Example");
    annotate("launch_app", &Seed::default(), &mut unrelated);
    assert!(unrelated.structured_content.is_none());
}

#[test]
fn error_launch_without_a_code_keeps_its_payload_and_text() {
    let mut result = ToolResult::error("Launch failed")
        .with_structured(json!({"pid":4242,"running":true,"windows":[]}));
    let before = serde_json::to_value(&result).unwrap();
    annotate("launch_app", &Seed::default(), &mut result);
    assert_eq!(serde_json::to_value(&result).unwrap(), before);
}

#[test]
fn ready_launch_with_producer_guidance_keeps_its_text() {
    let mut result = ToolResult::text("Launched Example")
        .with_structured(json!({"pid":4242,"windows":[{"window_id":7}],"launch_state":{"process_running":true,"window_ready":true},"hint":"Producer guidance","next_call":{"tool":"list_apps","arguments":{}}}));
    let before = serde_json::to_value(&result).unwrap();
    annotate("launch_app", &Seed::default(), &mut result);
    assert_eq!(serde_json::to_value(&result).unwrap(), before);
}

#[test]
fn macos_process_state_controls_pending_window_recovery() {
    for state in [
        json!({"process_running":false,"window_ready":false}),
        json!({"process_running":false}),
        json!({"process_running":true}),
    ] {
        let mut result = ToolResult::text("Launch")
            .with_structured(json!({"pid":4242,"windows":[],"launch_state":state}));
        annotate("launch_app", &Seed::default(), &mut result);
        let data = result.structured_content.unwrap();
        if state["process_running"] == true {
            assert_eq!(
                data["next_call"],
                json!({"tool":"list_windows","arguments":{"pid":4242}})
            );
        } else {
            assert!(data.get("hint").is_none());
            assert!(data.get("next_call").is_none());
        }
    }
}

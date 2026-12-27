// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One test per run_steps failure class seen in bench run v036: the call
//! shapes models sent, and what the batch does with them now.

use serde_json::json;

use super::{text, Harness};

// ── schema leniency ──────────────────────────────────────────────────────

#[tokio::test]
async fn observe_sent_as_a_string_is_refused() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [{"tool": "click", "args": {"pid": 7, "window_id": 3}}], "observe": "true"}))
        .await;
    assert_eq!(result.is_error, Some(true));
    assert!(text(&result).contains("observe"), "{}", text(&result));

    let result = harness
        .run(json!({"steps": [{"tool": "click", "args": {"pid": 7, "window_id": 3}}], "observe": "false"}))
        .await;
    assert_eq!(result.is_error, Some(true));
    assert!(text(&result).contains("observe"), "{}", text(&result));
}

#[tokio::test]
async fn string_scalars_in_step_args_are_coerced_before_validation() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [
            {"tool": "click", "args": {"pid": "7", "window_id": "3", "x": "10.5", "y": "4"}}
        ], "observe": {"include_screenshot": "false"}}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let click = harness.last("click");
    assert_eq!(click["pid"], 7);
    assert_eq!(click["window_id"], 3);
    assert_eq!(click["x"], 10.5);
    let observed = harness.last("get_window_state");
    assert_eq!(observed["include_screenshot"], false);
}

#[tokio::test]
async fn batch_level_pid_and_window_id_are_the_default_window() {
    let harness = Harness::new();
    // The v036 shape: pid/window_id once (as strings) on run_steps itself.
    let result = harness
        .run(json!({
            "pid": "37641",
            "window_id": "2126",
            "observe": false,
            "steps": [
                {"tool": "set_value", "args": {"element_token": "s0000000a:46", "value": "12:00"}},
                {"tool": "set_value", "args": {"element_token": "s0000000a:48", "value": "Juniper"}},
                {"tool": "click", "args": {"pid": 5, "window_id": 6}}
            ]
        }))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let calls = harness.calls["set_value"].lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    for call in &calls {
        assert_eq!(
            (call["pid"].clone(), call["window_id"].clone()),
            (json!(37641), json!(2126))
        );
    }
    // A step's own window wins over the batch default.
    let click = harness.last("click");
    assert_eq!(
        (click["pid"].clone(), click["window_id"].clone()),
        (json!(5), json!(6))
    );

    // Observe needs no window of its own when the batch names one.
    let result = harness
        .run(json!({"pid": 1, "window_id": 2, "steps": [{"press_key": {"key": "down"}}], "observe": true}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let observed = harness.last("get_window_state");
    assert_eq!(
        (observed["pid"].clone(), observed["window_id"].clone()),
        (json!(1), json!(2))
    );
}

#[tokio::test]
async fn an_empty_extra_step_field_is_ignored() {
    let harness = Harness::new();
    // v037a: `"args2": {}` next to a complete step.
    let result = harness
        .run(json!({"steps": [
            {"tool": "click", "args": {"pid": 7, "window_id": 3, "x": 1, "y": 2}, "args2": {}},
            {"tool": "click", "args": {"pid": 7, "window_id": 3}, "note": null}
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert_eq!(harness.hits("click"), 2);
    // One that carries something is still refused.
    let refused = harness
        .run(json!({"steps": [{"tool": "click", "args": {"pid": 7}, "args2": {"x": 1}}]}))
        .await;
    assert_eq!(refused.is_error, Some(true));
    assert!(
        text(&refused).contains("unknown field `args2`"),
        "{}",
        text(&refused)
    );
}

#[tokio::test]
async fn a_step_refused_for_background_delivery_says_how_or_falls_back() {
    let harness = Harness::new();
    // v037b: LibreOffice ignores background pixel clicks.
    let refused = "Background pixel click is not available for pid 2261: its libreoffice-vcl toolkit ignores background (PID-routed) mouse events. Retry this action with delivery_mode:\"foreground\"; Cua Driver will activate the window.";
    let result = harness
        .run(json!({"pid": 2261, "window_id": 181, "steps": [
            {"tool": "click", "args": {"x": 217, "y": 779, "fail_message": refused}}
        ]}))
        .await;
    assert_eq!(result.is_error, Some(true));
    assert!(
        text(&result).contains("\"foreground_fallback\":true"),
        "{}",
        text(&result)
    );
    assert!(text(&result).contains("from step 1"), "{}", text(&result));

    // With foreground_fallback the step is retried once in the foreground.
    // (The probe fails on fail_message either way, so check the retry.)
    let before = harness.hits("click");
    let _ = harness
        .run(
            json!({"pid": 2261, "window_id": 181, "foreground_fallback": true, "steps": [
                {"tool": "click", "args": {"x": 217, "y": 779, "fail_message": refused}}
            ]}),
        )
        .await;
    assert_eq!(harness.hits("click"), before + 2);
    assert_eq!(harness.last("click")["delivery_mode"], "foreground");
}

#[tokio::test]
async fn an_explicit_background_step_is_never_sent_in_the_foreground() {
    let harness = Harness::new();
    let refused = "Background pixel click is not available for pid 2261. Retry this action with delivery_mode:\"foreground\".";
    // The step's own mode, and run_steps' default, both opt out of the
    // fallback: explicit "background" is strict.
    for batch in [
        json!({"pid": 2261, "window_id": 181, "foreground_fallback": true, "steps": [
            {"tool": "click", "args": {"x": 1, "y": 2, "delivery_mode": "background", "fail_message": refused}}
        ]}),
        json!({"pid": 2261, "window_id": 181, "foreground_fallback": true, "delivery_mode": "background", "steps": [
            {"tool": "click", "args": {"x": 1, "y": 2, "fail_message": refused}}
        ]}),
    ] {
        let before = harness.hits("click");
        let result = harness.run(batch).await;
        assert_eq!(result.is_error, Some(true));
        assert_eq!(harness.hits("click"), before + 1, "{}", text(&result));
        assert_eq!(harness.last("click")["delivery_mode"], "background");
        assert!(
            !text(&result).contains("foreground_fallback"),
            "{}",
            text(&result)
        );
    }
}

#[tokio::test]
async fn a_background_refusal_without_escalation_is_not_retried_in_foreground() {
    let harness = Harness::new();
    let refusal = crate::delivery::background_unavailable_result_without_escalation(
        "Background delivery is not available; foreground delivery is also unavailable.",
        "background_unavailable",
        json!({"detail": "production Hyprland input plugin is unavailable"}),
        "Act on the element by its element_token if it has one.",
    );
    let message = match &refusal.content[0] {
        crate::protocol::Content::Text { text, .. } => text.clone(),
        _ => panic!("expected text content"),
    };
    let structured = refusal.structured_content.unwrap();

    for foreground_fallback in [false, true] {
        let before = harness.hits("click");
        let result = harness
            .run(json!({
                "pid": 1,
                "window_id": 2,
                "foreground_fallback": foreground_fallback,
                "steps": [{
                    "tool": "click",
                    "args": {
                        "x": 3,
                        "y": 4,
                        "fail_message": message,
                        "fail_structured": structured,
                    }
                }]
            }))
            .await;
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            harness.hits("click"),
            before + 1,
            "foreground_fallback={foreground_fallback}: {}",
            text(&result)
        );
        let out = text(&result);
        assert!(!out.contains("delivery_mode"), "{out}");
        assert!(!out.contains("foreground_fallback"), "{out}");
    }
}

#[tokio::test]
async fn a_step_whose_input_may_have_landed_is_never_replayed() {
    let harness = Harness::new();
    let hint = "Retry this action with delivery_mode:\"foreground\".";
    let escalation = json!({"recommended": "foreground", "reason": "background route failed"});
    // Each failure follows dispatch: the click may have landed, so sending it
    // again in the foreground could click twice, whatever the hint says.
    for structured in [
        json!({"code": "background_unavailable", "effect": "unverifiable",
               "suggestion": hint, "escalation": escalation}),
        json!({"code": "ax_timeout", "effect": "unknown", "escalation": escalation}),
        json!({"code": "background_unavailable", "effect": "partial",
               "delivery": {"mode": "background", "delivered_count": 2},
               "escalation": escalation}),
        json!({"effect": "unverifiable", "route": "accessibility",
               "delivery": {"mode": "unknown"}}),
        // Not a refusal either: a suspected no-op was still sent, and an
        // effect this rule does not know cannot show that nothing was.
        json!({"code": "background_unavailable", "effect": "suspected_noop",
               "escalation": escalation}),
        json!({"code": "background_unavailable", "effect": "not_yet_defined",
               "suggestion": hint, "escalation": escalation}),
        json!({"code": "background_unavailable", "effect": "refused",
               "delivery": {"mode": "background", "delivered_count": 1},
               "escalation": escalation}),
    ] {
        let before = harness.hits("click");
        let result = harness
            .run(
                json!({"pid": 1, "window_id": 2, "foreground_fallback": true, "steps": [
                    {"tool": "click", "args": {"x": 3, "y": 4, "fail_message": hint,
                                               "fail_structured": structured}}
                ]}),
            )
            .await;
        assert_eq!(result.is_error, Some(true));
        assert_eq!(harness.hits("click"), before + 1, "replayed: {structured}");
        assert!(
            !text(&result).contains("foreground_fallback"),
            "{}",
            text(&result)
        );
    }

    // A refusal raised before any input was sent, or one that proves nothing
    // landed (a macOS drag-and-drop that released without a drop), is still
    // replayed once.
    for structured in [
        json!({"code": "background_unavailable", "suggestion": hint, "escalation": escalation}),
        json!({"code": "background_unavailable", "effect": "refused", "escalation": escalation}),
        json!({"code": "background_unavailable", "effect": "no_drop", "escalation": escalation}),
    ] {
        let before = harness.hits("click");
        let _ = harness
            .run(
                json!({"pid": 1, "window_id": 2, "foreground_fallback": true, "steps": [
                    {"tool": "click", "args": {"x": 3, "y": 4, "fail_message": hint,
                                               "fail_structured": structured}}
                ]}),
            )
            .await;
        assert_eq!(
            harness.hits("click"),
            before + 2,
            "not replayed: {structured}"
        );
        assert_eq!(harness.last("click")["delivery_mode"], "foreground");
    }
}

#[test]
fn a_failed_batch_keeps_the_step_report_readable() {
    // v037c: a failed batch returned its step report plus a full read
    // (~4 100 characters); the client cut it to "1. click ok: ... AXCh",
    // hiding why step 2 failed.
    let report =
        "run_steps: step 2 of 2 failed\n1. click ok\n2. click ERROR (action): why".to_owned();
    let mut content = vec![
        crate::protocol::Content::text(report.clone()),
        crate::protocol::Content::text("x".repeat(6_000)),
    ];
    super::super::fit_error_text(&mut content, super::super::ERROR_TEXT_BUDGET);
    let text: String = content
        .iter()
        .filter_map(|part| match part {
            crate::protocol::Content::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(text.starts_with(&report));
    assert!(text.chars().count() <= super::super::ERROR_TEXT_BUDGET + 200);
    assert!(text.contains("call get_window_state for the full window"));
}

#[tokio::test]
async fn a_failed_batch_with_a_long_read_stays_within_the_budget() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [
            {"tool": "click", "args": {"pid": 7, "window_id": 3}},
            {"tool": "click", "args": {"pid": 7, "window_id": 3, "fail": true}}
        ], "observe": true}))
        .await;
    assert_eq!(result.is_error, Some(true));
    assert!(
        text(&result).contains("2. click ERROR"),
        "{}",
        text(&result)
    );
    assert!(text(&result).chars().count() <= super::super::ERROR_TEXT_BUDGET + 200);
}

#[tokio::test]
async fn batch_level_delivery_mode_is_the_steps_default() {
    let harness = Harness::new();
    // v037c: `delivery_mode` on run_steps itself was refused.
    let result = harness
        .run(
            json!({"pid": 7, "window_id": 3, "delivery_mode": "foreground", "steps": [
                {"tool": "click", "args": {"x": 1, "y": 2}},
                {"tool": "click", "args": {"x": 1, "y": 2, "delivery_mode": "background"}}
            ]}),
        )
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let calls = harness.calls["click"].lock().unwrap().clone();
    assert_eq!(calls[0]["delivery_mode"], "foreground");
    assert_eq!(
        calls[1]["delivery_mode"], "background",
        "a step's own mode wins"
    );
}

// ── failed steps ─────────────────────────────────────────────────────────

/// The hint and next call a refusal sets for itself reach the step report.
#[tokio::test]
async fn a_failed_step_reports_the_refusals_own_hint_and_next_call() {
    let harness = Harness::new();
    let hint = "Uncover the target window, then retry.";
    let next_call = json!({"tool": "list_windows", "arguments": {"pid": 1}});
    let result = harness
        .run(json!({"steps": [
            {"tool": "click", "args": {"pid": 1, "window_id": 2, "x": 3, "y": 4,
                "fail_message": "click refused: the window is covered",
                "fail_structured": {
                    "code": "background_occluded", "hint": hint, "next_call": next_call
                }}}
        ]}))
        .await;
    assert_eq!(result.is_error, Some(true));
    let step = &result.structured_content.as_ref().unwrap()["steps"][0];
    assert_eq!(step["code"], "background_occluded");
    assert_eq!(step["hint"], hint);
    assert_eq!(step["next_call"], next_call);
}

/// A stale target is the caller's to resolve: the batch reports the refusal
/// and neither re-finds the element nor sends the step again.
#[tokio::test]
async fn a_stale_token_is_reported_and_never_retried() {
    let harness = Harness::new();
    let result = harness
        .run(
            json!({"pid": 42, "window_id": 9, "foreground_fallback": true, "steps": [
                {"tool": "click", "args": {"element_token": "s000000ff:3",
                    "fail_message": "element_token is stale",
                    "fail_structured": {"code": "stale_element_token"}}},
                {"tool": "press_key", "args": {"key": "return"}}
            ]}),
        )
        .await;
    assert_eq!(result.is_error, Some(true));
    let structured = result.structured_content.unwrap();
    assert_eq!(structured["steps"][0]["code"], "stale_element_token");
    assert_eq!(harness.hits("click"), 1);
    assert_eq!(harness.hits("press_key"), 0);
    assert_eq!(harness.hits("get_window_state"), 0);
}

/// A refusal's first line is cut at the message limit before it says why, so
/// the step's line carries the structured reasons too.
#[tokio::test]
async fn a_refused_step_line_names_the_structured_reason() {
    let harness = Harness::new();
    for (structured, expected) in [
        (
            json!({"code": "background_unavailable", "reason": "popup_menu_would_raise_window",
                "type_select": "activation_showed_windows"}),
            "why (reason: popup_menu_would_raise_window, type_select: activation_showed_windows)",
        ),
        (
            json!({"reason": "window_not_key"}),
            "why (reason: window_not_key)",
        ),
        (json!({"code": "x"}), "ERROR (action): why"),
    ] {
        let result = harness
            .run(
                json!({"steps": [{"tool": "click", "args": {"pid": 1, "window_id": 2,
                "fail_message": "why", "fail_structured": structured}}]}),
            )
            .await;
        assert!(text(&result).ends_with(expected), "{}", text(&result));
    }
}

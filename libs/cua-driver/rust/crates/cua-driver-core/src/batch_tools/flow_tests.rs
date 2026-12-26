// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `run_steps` v2 against a fake two-screen app: steps that name their
//! target, waits, checks and the end-of-batch summary.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::{
    protocol::{Content, ToolResult},
    tool::{Tool, ToolDef, ToolRegistry},
};

/// What the fake app shows.
#[derive(Default)]
struct Ui {
    screen: u8,
    email: String,
    dialog_open: bool,
    /// A transient popup (no useful controls) stacked on top.
    bubble_open: bool,
    /// A second instance of the app (pid 43) whose window 11 also has an
    /// "Email" field: two documents of one editor.
    second_instance: bool,
    /// When set, `list_windows` returns these entries instead of the built-in flags.
    custom_windows: Option<Vec<Value>>,
    /// Extra scripted replies for `get_window_state` on a given `window_id`
    /// (drained FIFO per matching call).
    read_errors: std::collections::VecDeque<(u64, ToolResult)>,
    /// Reads left before the "Finish" button appears on screen 2.
    finish_delay_reads: u32,
    /// One-shot wall-clock stall on the next `get_window_state` call, simulating
    /// host preemption without advancing Tokio's paused clock.
    read_stall: Option<Duration>,
    snapshot: u32,
    /// (window_id, element_token, label) of each window's latest read: a
    /// read replaces only its own window's tokens, as the snapshot store
    /// keeps one snapshot per window.
    last_labels: Vec<(u64, String, String)>,
    calls: Vec<(String, Value)>,
}

impl Ui {
    fn elements(&mut self, window_id: u64) -> Vec<(&'static str, String, Option<String>)> {
        // 9 and the ids from 20 up are windows without an "Email" field.
        if window_id == 9 || window_id >= 20 {
            return vec![("AXButton", "Done".into(), None)];
        }
        if window_id == 11 {
            return vec![
                ("AXTextField", "Email".into(), None),
                ("AXButton", "Save".into(), None),
            ];
        }
        if window_id == 8 {
            return vec![
                ("AXButton", "Discard".into(), None),
                ("AXButton", "Keep".into(), None),
            ];
        }
        match self.screen {
            0 => vec![
                ("AXTextField", "Email".into(), Some(self.email.clone())),
                ("AXButton", "Next".into(), None),
                ("AXButton", "OK".into(), None),
                ("AXButton", "OK".into(), None),
            ],
            _ => {
                let mut rows = vec![("AXButton", "Back".into(), None)];
                if self.finish_delay_reads == 0 {
                    rows.push(("AXButton", "Finish".into(), None));
                } else {
                    self.finish_delay_reads -= 1;
                }
                rows
            }
        }
    }
}

struct Fake {
    def: ToolDef,
    ui: Arc<Mutex<Ui>>,
}

#[async_trait]
impl Tool for Fake {
    fn def(&self) -> &ToolDef {
        &self.def
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let mut ui = self.ui.lock().unwrap();
        let name = self.def.name.clone();
        ui.calls.push((name.clone(), args.clone()));
        match name.as_str() {
            "list_windows" => {
                let mut windows = if let Some(custom) = &ui.custom_windows {
                    custom.clone()
                } else {
                    let mut windows = vec![json!({
                        "pid": 42, "window_id": 7, "app_name": "Demo", "title": "Main",
                        "z_index": 1, "is_on_screen": true,
                        "bounds": {"x": 0.0, "y": 0.0, "width": 800.0, "height": 600.0}
                    })];
                    if ui.dialog_open {
                        windows.push(json!({
                            "pid": 42, "window_id": 8, "app_name": "Demo", "title": "Unsaved changes",
                            "z_index": 2, "is_on_screen": true,
                            "transient_for": 7,
                            "bounds": {"x": 100.0, "y": 100.0, "width": 300.0, "height": 200.0}
                        }));
                    }
                    if ui.second_instance {
                        windows.push(json!({
                            "pid": 43, "window_id": 11, "app_name": "Demo", "title": "Scratch",
                            "z_index": 4, "is_on_screen": true,
                            "bounds": {"x": 200.0, "y": 200.0, "width": 800.0, "height": 600.0}
                        }));
                    }
                    if ui.bubble_open {
                        windows.push(json!({
                            "pid": 42, "window_id": 9, "app_name": "Demo", "title": "Bookmark added",
                            "z_index": 3, "is_on_screen": true,
                            "bounds": {"x": 500.0, "y": 0.0, "width": 200.0, "height": 100.0}
                        }));
                    }
                    windows
                };
                if let Some(pid) = args.get("pid").and_then(Value::as_i64) {
                    windows.retain(|window| window["pid"].as_i64() == Some(pid));
                }
                ToolResult::text("windows").with_structured(json!({ "windows": windows }))
            }
            "list_apps" => ToolResult::text("apps").with_structured(json!({
                "apps": [{"pid": 42, "name": "Demo", "bundle_id": "com.example.demo", "running": true, "active": false}]
            })),
            "get_window_state" => {
                if let Some(stall) = ui.read_stall.take() {
                    std::thread::sleep(stall);
                }
                let window_id = args["window_id"].as_u64().unwrap_or(7);
                if let Some(position) = ui.read_errors.iter().position(|(id, _)| *id == window_id) {
                    let (_, reply) = ui.read_errors.remove(position).unwrap();
                    return reply;
                }
                let pid = if window_id == 11 { 43 } else { 42 };
                ui.snapshot += 1;
                let snapshot = ui.snapshot;
                let rows = ui.elements(window_id);
                let mut markdown = String::from("- [0] AXWindow \"Demo\"\n");
                let mut elements = Vec::new();
                ui.last_labels.retain(|(window, _, _)| *window != window_id);
                for (offset, (role, label, value)) in rows.iter().enumerate() {
                    let index = offset + 1;
                    markdown.push_str(&format!("  - [{index}] {role} \"{label}\"\n"));
                    let mut element = json!({
                        "element_index": index,
                        "element_token": format!("s{snapshot:08x}:{index}"),
                        "role": role,
                        "depth": 1,
                        "label": label,
                        "frame": {"x": 0, "y": 0, "w": 10, "h": 10},
                    });
                    if let Some(value) = value.as_ref().filter(|value| !value.is_empty()) {
                        element["value"] = json!(value);
                    }
                    elements.push(element);
                    ui.last_labels.push((
                        window_id,
                        format!("s{snapshot:08x}:{index}"),
                        label.clone(),
                    ));
                }
                if ui.screen == 1 && window_id == 7 {
                    markdown.push_str("  - AXStaticText \"Step 2 of 2\"\n");
                }
                ToolResult::text(markdown.clone()).with_structured(json!({
                    "pid": pid,
                    "window_id": window_id,
                    "snapshot_id": format!("s{snapshot:08x}"),
                    "elements": elements,
                    "tree_markdown": markdown,
                }))
            }
            "click" | "set_value" => {
                let token = args["element_token"].as_str().unwrap_or_default();
                let label = ui
                    .last_labels
                    .iter()
                    .find(|(_, candidate, _)| candidate == token)
                    .map(|(_, _, label)| label.clone());
                let Some(label) = label else {
                    return ToolResult::error(format!("{name}: stale or unknown element_token {token}"));
                };
                match (name.as_str(), label.as_str()) {
                    ("set_value", "Email") => {
                        ui.email = args["value"].as_str().unwrap_or_default().to_owned()
                    }
                    ("click", "Next") => ui.screen = 1,
                    ("click", "Back") => ui.dialog_open = true,
                    ("click", "Keep") | ("click", "Discard") => ui.dialog_open = false,
                    _ => {}
                }
                ToolResult::text(format!("{name} {label} done"))
            }
            other => ToolResult::text(format!("{other} done")),
        }
    }
}

struct Harness {
    registry: Arc<ToolRegistry>,
    ui: Arc<Mutex<Ui>>,
}

impl Harness {
    fn new() -> Self {
        let ui = Arc::new(Mutex::new(Ui::default()));
        let mut registry = ToolRegistry::new();
        for name in super::BATCHABLE_TOOLS.iter().copied().chain([
            "get_window_state",
            "list_windows",
            "list_apps",
        ]) {
            registry.register(Box::new(Fake {
                def: ToolDef {
                    name: name.into(),
                    description: "fake".into(),
                    input_schema: json!({
                        "type": "object",
                        "properties": {
                            "pid": {"type": "integer"},
                            "window_id": {"type": "integer"},
                            "element_token": {"type": "string"},
                            "value": {"type": "string"},
                            "key": {"type": "string"},
                            "x": {"type": "number"},
                            "y": {"type": "number"}
                        }
                    }),
                    read_only: matches!(name, "get_window_state" | "list_windows" | "list_apps"),
                    destructive: false,
                    idempotent: false,
                    open_world: false,
                },
                ui: ui.clone(),
            }));
        }
        registry.register_session_tools();
        let registry = Arc::new(registry);
        registry.init_self_weak();
        Self { registry, ui }
    }

    async fn run(&self, args: Value) -> ToolResult {
        self.registry.invoke(super::RUN_STEPS_TOOL, args).await
    }

    fn calls(&self, tool: &str) -> Vec<Value> {
        self.ui
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|(name, _)| name == tool)
            .map(|(_, args)| args.clone())
            .collect()
    }
}

fn text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|content| match content {
            Content::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn one_batch_crosses_screens_by_name() {
    let harness = Harness::new();
    let result = harness
        .run(json!({
            "steps": [
                {"set_value": {"app": "Demo", "role": "textfield", "name": "email", "value": "ada@example.com"},
                 "expect": {"role": "textfield", "name": "Email", "value": "ada@example.com"}},
                {"click": {"role": "button", "name": "Next"}, "expect": {"text": "Step 2"}},
                {"tool": "click", "args": {"role": "button", "name": "Back"},
                 "expect": {"app": "Demo", "window": "Unsaved", "role": "button", "name": "Keep"}},
                {"click": {"role": "button", "name": "Keep"},
                 "expect": {"name": "Keep", "gone": true}}
            ],
            "observe": true
        }))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let structured = result.structured_content.clone().unwrap();
    assert_eq!(structured["executed"], 4);
    // The Keep button lives in the dialog window that opened on top: the
    // app-level target found it there without a window id.
    assert_eq!(structured["steps"][3]["target"]["window"]["window_id"], 8);
    assert!(
        text(&result).contains("on [2] AXButton \"Keep\""),
        "{}",
        text(&result)
    );

    let clicks = harness.calls("click");
    assert_eq!(clicks.len(), 3);
    assert_eq!(clicks[0]["pid"], 42);
    assert_eq!(clicks[0]["window_id"], 7);
    assert!(
        clicks[0].get("role").is_none(),
        "selector keys never reach the tool"
    );
    assert!(clicks[0]["element_token"].as_str().unwrap().ends_with(":2"));
    assert_eq!(harness.ui.lock().unwrap().email, "ada@example.com");

    // Lookup reads ask for full_output, which `since` never remembers; the
    // end observation is the one diff read, of the last window used.
    let reads = harness.calls("get_window_state");
    let observed = reads.last().unwrap();
    assert_eq!(observed["since"], "latest");
    // Lookup reads are full_output, which `since` never remembers; the only
    // other reads are one plain baseline per window the batch looked in.
    let baselines: Vec<u64> = reads[..reads.len() - 1]
        .iter()
        .filter(|read| read["full_output"] != true)
        .map(|read| read["window_id"].as_u64().unwrap())
        .collect();
    assert_eq!(baselines, [7, 8], "{reads:?}");
}

#[tokio::test]
async fn several_matches_fail_with_the_candidates_and_nth_picks_one() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [
            {"click": {"app": "Demo", "role": "button", "name": "OK"}},
            {"click": {"role": "button", "name": "Next"}}
        ]}))
        .await;
    assert_eq!(result.is_error, Some(true));
    let structured = result.structured_content.clone().unwrap();
    assert_eq!(structured["failed_step"], 0);
    assert_eq!(structured["steps"][0]["phase"], "find");
    assert_eq!(structured["steps"][0]["code"], "ambiguous");
    let message = text(&result);
    assert!(message.contains("2 elements match"), "{message}");
    assert!(message.contains("nth 1: [4] AXButton \"OK\""), "{message}");
    assert!(harness.calls("click").is_empty(), "nothing clicked");

    let result = harness
        .run(json!({"steps": [{"click": {"app": "Demo", "role": "button", "name": "OK", "nth": 1}}]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert!(harness.calls("click")[0]["element_token"]
        .as_str()
        .unwrap()
        .ends_with(":4"));
}

#[tokio::test]
async fn an_element_in_two_windows_of_the_app_is_refused_until_one_is_named() {
    let harness = Harness::new();
    harness.ui.lock().unwrap().second_instance = true;
    let result = harness
        .run(json!({"steps": [
            {"set_value": {"app": "Demo", "role": "textfield", "name": "Email", "value": "ada"}}
        ]}))
        .await;
    assert_eq!(result.is_error, Some(true));
    let structured = result.structured_content.clone().unwrap();
    assert_eq!(structured["steps"][0]["phase"], "find");
    assert_eq!(structured["steps"][0]["code"], "ambiguous_window");
    let message = text(&result);
    assert!(
        message.contains("pid 43 Demo window 11 \"Scratch\"")
            && message.contains("pid 42 Demo window 7 \"Main\""),
        "{message}"
    );
    assert!(harness.calls("set_value").is_empty(), "nothing typed");

    // An element only one window holds is still found by app name.
    let result = harness
        .run(json!({"steps": [{"click": {"app": "Demo", "role": "button", "name": "Save"}}]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let target = &result.structured_content.unwrap()["steps"][0]["target"]["window"];
    assert_eq!(
        (target["pid"].as_i64(), target["window_id"].as_u64()),
        (Some(43), Some(11))
    );

    // Naming the window settles it, and the report echoes the target.
    let result = harness
        .run(json!({"steps": [
            {"set_value": {"app": "Demo", "window": "Scratch", "role": "textfield", "name": "Email", "value": "ada"}}
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let set = &harness.calls("set_value")[0];
    assert_eq!(
        (set["pid"].as_i64(), set["window_id"].as_u64()),
        (Some(43), Some(11))
    );
    let target = &result.structured_content.unwrap()["steps"][0]["target"]["window"];
    assert_eq!(target["title"], "Scratch");
}

#[tokio::test]
async fn every_window_of_the_app_is_searched_however_many_are_open() {
    let harness = Harness::new();
    let mut windows = vec![
        demo_window(42, 7, "Main", 1, true),
        demo_window(43, 11, "Scratch", 9, true),
    ];
    windows.extend((20..26).map(|id| demo_window(42, id, "Other", id as i64 - 18, true)));
    harness.ui.lock().unwrap().custom_windows = Some(windows);

    // The bottom window also holds the element, so the top one is refused.
    let result = harness
        .run(json!({"steps": [
            {"set_value": {"app": "Demo", "role": "textfield", "name": "Email", "value": "ada"}}
        ]}))
        .await;
    assert_eq!(
        result.structured_content.as_ref().unwrap()["steps"][0]["code"],
        "ambiguous_window",
        "{}",
        text(&result)
    );
    assert!(harness.calls("set_value").is_empty(), "nothing typed");

    // An element only the bottom window holds is found, and is not "gone".
    let result = harness
        .run(json!({"steps": [{"click": {"app": "Demo", "role": "button", "name": "Next"}}]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert_eq!(harness.calls("click")[0]["window_id"], 7);
    let result = harness
        .run(json!({"app": "Demo", "steps": [
            {"expect": [{"role": "button", "name": "Back", "gone": true, "timeout_ms": 0}]}
        ]}))
        .await;
    assert_eq!(result.is_error, Some(true), "{}", text(&result));
}

#[tokio::test]
async fn a_step_without_an_element_refuses_an_app_running_twice() {
    let harness = Harness::new();
    // A dialog of the same process on top still gets the keys, also when
    // an earlier step opened it and this step inherits only the app.
    harness.ui.lock().unwrap().screen = 1;
    let result = harness
        .run(json!({"steps": [
            {"click": {"app": "Demo", "role": "button", "name": "Back"}},
            {"press_key": {"key": "return"}}
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let pressed = &harness.calls("press_key")[0];
    assert_eq!(
        (pressed["pid"].as_i64(), pressed["window_id"].as_u64()),
        (Some(42), Some(8))
    );

    let harness = Harness::new();
    harness.ui.lock().unwrap().second_instance = true;
    let result = harness
        .run(json!({"steps": [{"press_key": {"app": "Demo", "key": "a"}}]}))
        .await;
    assert_eq!(result.is_error, Some(true));
    let structured = result.structured_content.clone().unwrap();
    assert_eq!(structured["steps"][0]["code"], "ambiguous_window");
    assert!(harness.calls("press_key").is_empty(), "no key sent");

    let result = harness
        .run(json!({"steps": [{"press_key": {"app": "Demo", "window": "Main", "key": "a"}}]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let pressed = &harness.calls("press_key")[0];
    assert_eq!(
        (pressed["pid"].as_i64(), pressed["window_id"].as_u64()),
        (Some(42), Some(7))
    );
}

#[tokio::test]
async fn a_missing_target_waits_then_names_the_nearest_elements() {
    let harness = Harness::new();
    let started = std::time::Instant::now();
    let result = harness
        .run(json!({"steps": [
            {"click": {"app": "com.example.demo", "role": "button", "name": "Submit"}, "timeout_ms": 600}
        ]}))
        .await;
    let elapsed = started.elapsed();
    assert_eq!(result.is_error, Some(true));
    let message = text(&result);
    assert!(
        message.contains("1. click ERROR (find): no button \"Submit\""),
        "{message}"
    );
    assert!(
        message.contains("nearest: [2] AXButton \"Next\""),
        "{message}"
    );
    assert!(message.contains("waited"), "{message}");
    assert!(elapsed >= Duration::from_millis(500), "{elapsed:?}");
    assert!(elapsed < Duration::from_millis(2_000), "{elapsed:?}");
}

#[tokio::test]
async fn a_named_target_that_appears_late_is_waited_for() {
    let harness = Harness::new();
    harness.ui.lock().unwrap().screen = 1;
    harness.ui.lock().unwrap().finish_delay_reads = 2;
    let result = harness
        .run(json!({"steps": [
            {"wait_for": {"app": "Demo", "text": "Step 2"}},
            {"click": {"role": "button", "name": "Finish"}}
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert_eq!(harness.calls("click").len(), 1);
}

#[tokio::test]
async fn short_wait_rechecks_a_transition_but_zero_timeout_reads_once() {
    for timeout in [0, 90] {
        let harness = Harness::new();
        {
            let mut ui = harness.ui.lock().unwrap();
            ui.screen = 1;
            ui.finish_delay_reads = 1;
        }
        let result = harness
            .run(json!({"steps": [
                {"wait_for": {"app": "Demo", "name": "Finish", "timeout_ms": timeout}}
            ]}))
            .await;
        let report = result.structured_content.unwrap();
        if timeout == 0 {
            assert_eq!(report["steps"][0]["code"], "not_found");
            assert_eq!(harness.calls("get_window_state").len(), 1);
        } else {
            assert_eq!(report["steps"][0]["wait_for"]["ok"], true);
            assert_eq!(harness.calls("get_window_state").len(), 2);
        }
    }
}

// The paused clock moves only when the batch sleeps, so a slow first call in
// the process cannot push the elapsed time past the upper bound.
#[tokio::test(start_paused = true)]
async fn a_target_that_appears_just_after_the_first_read_is_found_within_a_short_timeout() {
    let harness = Harness::new();
    harness.ui.lock().unwrap().screen = 1;
    // Warm the batch path: a process's first read can outlast the 50 ms budget (#9706).
    harness
        .run(json!({"steps": [{"wait_for": {"app": "Demo", "text": "Step 2"}}]}))
        .await;
    harness.ui.lock().unwrap().finish_delay_reads = 1;
    let started = tokio::time::Instant::now();
    let result = harness
        .run(json!({"steps": [
            {"click": {"app": "Demo", "role": "button", "name": "Finish"}, "timeout_ms": 50}
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert_eq!(harness.calls("click").len(), 1);
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test(start_paused = true)]
async fn locator_deadlines_follow_paused_tokio_clock_across_wall_clock_stalls() {
    // Advance virtual time past MAX_BATCH_MS before starting so the batch
    // deadline would already be expired if it were read from std::time::Instant.
    tokio::time::advance(Duration::from_millis(super::MAX_BATCH_MS + 1_000)).await;
    for step in [
        json!({"click": {"app": "Demo", "role": "button", "name": "Finish"}, "timeout_ms": 50}),
        json!({"wait_for": {"app": "Demo", "name": "Finish", "timeout_ms": 50}}),
    ] {
        let harness = Harness::new();
        {
            let mut ui = harness.ui.lock().unwrap();
            ui.screen = 1;
            ui.finish_delay_reads = 1;
            ui.read_stall = Some(Duration::from_millis(60));
        }
        let started = tokio::time::Instant::now();
        let result = harness.run(json!({"steps": [step]})).await;
        assert_ne!(result.is_error, Some(true), "{}", text(&result));
        assert_eq!(harness.calls("get_window_state").len(), 2);
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "{:?}",
            started.elapsed()
        );
    }
}

// A busy machine must not change how often the target is read.
#[tokio::test(start_paused = true)]
async fn a_missing_target_is_read_a_bounded_number_of_times() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [
            {"click": {"app": "Demo", "role": "button", "name": "Submit"}, "timeout_ms": 1_000}
        ]}))
        .await;
    assert_eq!(result.is_error, Some(true));
    let reads = harness.calls("get_window_state").len();
    // Three early retries on top of the 100 ms cadence (about ten reads).
    assert!(reads <= 14, "{reads} reads");
}

#[tokio::test]
async fn a_failed_expect_stops_the_batch_and_says_what_was_found() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [
            {"set_value": {"app": "Demo", "role": "textfield", "name": "Email", "value": "bob"},
             "expect": {"name": "Email", "value": "ada", "timeout_ms": 300}},
            {"click": {"role": "button", "name": "Next"}}
        ], "observe": true}))
        .await;
    assert_eq!(result.is_error, Some(true));
    let structured = result.structured_content.clone().unwrap();
    assert_eq!(structured["failed_step"], 0);
    assert_eq!(structured["steps"][0]["phase"], "expect");
    assert_eq!(structured["steps"][0]["code"], "unexpected_state");
    let message = text(&result);
    assert!(message.contains("value=\"bob\""), "{message}");
    assert!(harness.calls("click").is_empty(), "later steps never run");
    // The failed batch is still observed, in the window it was working in.
    assert_eq!(structured["observation"]["ok"], true);
    assert_eq!(
        harness.calls("get_window_state").last().unwrap()["window_id"],
        7
    );
}

#[tokio::test]
async fn a_check_only_step_and_gone_on_a_closed_window() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [
            {"expect": {"app": "Demo", "window": "Unsaved", "name": "Keep", "gone": true, "timeout_ms": 0}}
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert!(harness.calls("click").is_empty());
}

#[tokio::test]
async fn bad_v2_steps_are_rejected_before_anything_runs() {
    let harness = Harness::new();
    for (step, needle) in [
        (json!({"click": {"pid": 1}, "args": {}}), "drop `args`"),
        (json!({"click": {}, "press_key": {}}), "one action per step"),
        (
            json!({"drag": {"app": "Demo", "name": "x"}}),
            "drag takes coordinates",
        ),
        (
            json!({"click": {"app": "Demo", "name": "x", "element_token": "s1:1"}}),
            "not both",
        ),
        (json!({"click": {"name": "Next"}}), "no window"),
        (
            json!({"wait_for": {"app": "Demo"}}),
            "needs `role`, `name` or `text`",
        ),
        (json!({"expect": []}), "1 to 4 checks"),
        (json!({}), "empty step"),
        (
            json!({"click": {"app": "Demo", "name": "x"}, "timeout_ms": 99999}),
            "timeout_ms",
        ),
        (json!({"wait": {"app": "Demo"}}), "cannot run in a batch"),
    ] {
        let result = harness
            .run(json!({"steps": [{"press_key": {"key": "a"}}, step.clone()]}))
            .await;
        assert_eq!(result.is_error, Some(true), "{step}");
        let message = text(&result);
        assert!(message.contains("step 2"), "{step}: {message}");
        assert!(message.contains(needle), "{step}: {message}");
    }
    assert!(harness.calls("press_key").is_empty());
    assert!(harness.calls("list_windows").is_empty());
}

#[tokio::test]
async fn later_steps_inherit_the_window() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [
            {"click": {"app": "Demo", "role": "textfield", "name": "Email"}},
            {"press_key": {"key": "tab"}}
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let pressed = &harness.calls("press_key")[0];
    assert_eq!(pressed["pid"], 42);
    assert_eq!(pressed["window_id"], 7);
}

#[tokio::test]
async fn a_popup_on_top_does_not_hide_the_main_window() {
    let harness = Harness::new();
    harness.ui.lock().unwrap().bubble_open = true;
    let result = harness
        .run(json!({"steps": [
            {"click": {"app": "Demo", "role": "button", "name": "Next"}, "expect": {"text": "Step 2"}}
        ], "observe": true}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let structured = result.structured_content.clone().unwrap();
    assert_eq!(structured["steps"][0]["target"]["window"]["window_id"], 7);
    // The observation follows the window the batch acted in, not the popup.
    assert_eq!(
        harness.calls("get_window_state").last().unwrap()["window_id"],
        7
    );

    // A miss names the window with the most elements, and says how many
    // windows were searched.
    let result = harness
        .run(json!({"steps": [
            {"click": {"app": "Demo", "role": "button", "name": "Publish"}, "timeout_ms": 0}
        ]}))
        .await;
    let message = text(&result);
    assert!(message.contains("searched 2 windows"), "{message}");
    assert!(message.contains("window 7"), "{message}");
}

#[tokio::test]
async fn a_check_only_step_names_the_window_to_observe() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [{"expect": {"app": "Demo", "text": "Email", "timeout_ms": 0}}], "observe": true}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert_eq!(
        result.structured_content.unwrap()["observation"]["ok"],
        true
    );
    assert_eq!(
        harness.calls("get_window_state").last().unwrap()["window_id"],
        7
    );
}

#[tokio::test]
async fn the_end_observation_diffs_against_the_batch_start() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [
            {"set_value": {"app": "Demo", "role": "textfield", "name": "Email", "value": "a@b.c"}}
        ], "observe": true}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let reads = harness.calls("get_window_state");
    // First a plain read with the observation's budget (remembered by
    // `since`), then the full lookup read, then the end diff.
    assert_eq!(reads[0]["max_elements"], 250);
    assert!(reads[0].get("full_output").is_none());
    assert_eq!(reads[1]["full_output"], true);
    let last = reads.last().unwrap();
    assert_eq!(last["since"], "latest");
    assert_eq!(last["max_elements"], 250);
    assert_eq!(reads.len(), 3, "one baseline per window, not per poll");

    // Without observe there is no baseline read.
    let before = harness.calls("get_window_state").len();
    harness
        .run(json!({"steps": [{"click": {"app": "Demo", "role": "button", "name": "Next"}}]}))
        .await;
    assert_eq!(harness.calls("get_window_state").len(), before + 1);
}

#[tokio::test]
async fn a_trailing_get_window_state_in_shorthand_is_the_observation() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [
            {"click": {"app": "Demo", "role": "button", "name": "Next"}},
            {"get_window_state": {}}
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let structured = result.structured_content.unwrap();
    assert_eq!(structured["total"], 1, "the read is not a step");
    assert_eq!(structured["observation"]["ok"], true);
    assert_eq!(
        harness.calls("get_window_state").last().unwrap()["window_id"],
        7
    );
}

fn demo_window(pid: i64, window_id: u64, title: &str, z_index: i64, on_screen: bool) -> Value {
    json!({
        "pid": pid,
        "window_id": window_id,
        "app_name": "Demo",
        "title": title,
        "z_index": z_index,
        "is_on_screen": on_screen,
        "bounds": {"x": 0.0, "y": 0.0, "width": 800.0, "height": 600.0},
    })
}

#[tokio::test]
async fn ambiguous_window_title_substring_within_same_pid_is_refused() {
    let harness = Harness::new();
    let mut dialog = demo_window(42, 8, "Draft - Confirm", 2, true);
    dialog["transient_for"] = json!(7);
    harness.ui.lock().unwrap().custom_windows =
        Some(vec![demo_window(42, 7, "Draft 1", 1, true), dialog]);

    // Even for a same-pid dialog over its owner, a `window` substring matching
    // both on-screen windows must fail with `ambiguous_window`.
    for step in [
        json!({"press_key": {"app": "Demo", "window": "Draft", "key": "a"}}),
        json!({"press_key": {"pid": 42, "window": "Draft", "key": "a"}}),
    ] {
        let result = harness.run(json!({"steps": [step.clone()]})).await;
        assert_eq!(result.is_error, Some(true), "{step}");
        assert_eq!(
            result.structured_content.as_ref().unwrap()["steps"][0]["code"],
            "ambiguous_window",
            "{step}: {}",
            text(&result)
        );
    }
    assert!(harness.calls("press_key").is_empty());

    // Narrowing the substring resolves uniquely.
    let result = harness
        .run(json!({"steps": [{"press_key": {"app": "Demo", "window": "Confirm", "key": "a"}}]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert_eq!(harness.calls("press_key")[0]["window_id"], 8);
}

#[tokio::test]
async fn same_pid_independent_documents_are_refused_while_transient_dialog_resolves() {
    let harness = Harness::new();
    harness.ui.lock().unwrap().custom_windows = Some(vec![
        demo_window(42, 7, "Doc A", 1, true),
        demo_window(42, 8, "Doc B", 2, true),
    ]);
    let result = harness
        .run(json!({"steps": [{"press_key": {"app": "Demo", "key": "a"}}]}))
        .await;
    assert_eq!(result.is_error, Some(true));
    assert_eq!(
        result.structured_content.as_ref().unwrap()["steps"][0]["code"],
        "ambiguous_window",
        "{}",
        text(&result)
    );
    assert!(harness.calls("press_key").is_empty());

    // Adding a transient dialog over Doc A still refuses when Doc B is open.
    let mut dialog = demo_window(42, 9, "Unsaved changes", 3, true);
    dialog["transient_for"] = json!(7);
    harness.ui.lock().unwrap().custom_windows = Some(vec![
        demo_window(42, 7, "Doc A", 1, true),
        demo_window(42, 8, "Doc B", 2, true),
        dialog.clone(),
    ]);
    let result = harness
        .run(json!({"steps": [{"press_key": {"app": "Demo", "key": "return"}}]}))
        .await;
    assert_eq!(
        result.structured_content.as_ref().unwrap()["steps"][0]["code"],
        "ambiguous_window"
    );

    // With only Doc A and its transient dialog open, the frontmost dialog wins.
    harness.ui.lock().unwrap().custom_windows =
        Some(vec![demo_window(42, 7, "Doc A", 1, true), dialog]);
    let result = harness
        .run(json!({"steps": [{"press_key": {"app": "Demo", "key": "return"}}]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert_eq!(harness.calls("press_key")[0]["window_id"], 9);
}

#[tokio::test]
async fn one_on_screen_and_one_off_screen_window_across_pids_resolves_cleanly() {
    let harness = Harness::new();
    harness.ui.lock().unwrap().custom_windows = Some(vec![
        demo_window(42, 7, "Main", 1, true),
        demo_window(43, 11, "Scratch", 4, false),
    ]);
    let result = harness
        .run(json!({"steps": [{"press_key": {"app": "Demo", "key": "a"}}]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let pressed = &harness.calls("press_key")[0];
    assert_eq!(
        (pressed["pid"].as_i64(), pressed["window_id"].as_u64()),
        (Some(42), Some(7))
    );

    // When both are off-screen, neither wins silently.
    harness.ui.lock().unwrap().custom_windows = Some(vec![
        demo_window(42, 7, "Main", 1, false),
        demo_window(43, 11, "Scratch", 4, false),
    ]);
    let result = harness
        .run(json!({"steps": [{"press_key": {"app": "Demo", "key": "a"}}]}))
        .await;
    assert_eq!(
        result.structured_content.as_ref().unwrap()["steps"][0]["code"],
        "ambiguous_window"
    );
}

#[tokio::test]
async fn auxiliary_windows_are_ignored_unless_window_id_is_pinned() {
    let harness = Harness::new();
    let mut indicator = demo_window(42, 11, "Window", 5, true);
    indicator["kind"] = json!("window_sharing_indicator");
    let mut popup = demo_window(42, 9, "Suggestions", 6, true);
    popup["kind"] = json!("passive_popup");
    harness.ui.lock().unwrap().custom_windows =
        Some(vec![demo_window(42, 7, "Main", 1, true), indicator, popup]);

    // Neither indicator nor passive popup causes ambiguity or gets searched.
    let result = harness
        .run(json!({"steps": [
            {"set_value": {"app": "Demo", "role": "textfield", "name": "Email", "value": "ada"}},
            {"press_key": {"key": "return"}}
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert_eq!(harness.calls("set_value")[0]["window_id"], 7);
    assert_eq!(harness.calls("press_key")[0]["window_id"], 7);
    assert!(harness
        .calls("get_window_state")
        .iter()
        .all(|call| call["window_id"] == 7));

    // Explicitly pinning the auxiliary window_id still targets it.
    let result = harness
        .run(json!({"steps": [
            {"click": {"app": "Demo", "window_id": 9, "role": "button", "name": "Done"}}
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert_eq!(harness.calls("click")[0]["window_id"], 9);
}

#[tokio::test(start_paused = true)]
async fn disappeared_secondary_window_during_find_is_skipped_or_retried_while_hard_errors_fail() {
    // 1. Topmost secondary window vanishes mid-lookup -> skipped, main window wins.
    for error in [
        ToolResult::error("window_id 11 is not a live window")
            .with_structured(json!({"code": "window_id_not_found"})),
        ToolResult::error("closed").with_structured(json!({"code": "window_closed"})),
        ToolResult::error("missing").with_structured(json!({"code": "window_not_found"})),
        ToolResult::error("missing").with_structured(json!({"code": "not_found"})),
        ToolResult::error(
            "Window target pid 43, window_id 11 is stale or no longer running; refresh list_windows.",
        ),
        ToolResult::error("No window with window_id 11 exists."),
    ] {
        let harness = Harness::new();
        {
            let mut ui = harness.ui.lock().unwrap();
            ui.second_instance = true;
            ui.read_errors.push_back((11, error));
        }
        let result = harness
            .run(json!({"steps": [
                {"set_value": {"app": "Demo", "role": "textfield", "name": "Email", "value": "ada"}, "timeout_ms": 0}
            ]}))
            .await;
        assert_ne!(result.is_error, Some(true), "{}", text(&result));
        assert_eq!(harness.calls("set_value")[0]["window_id"], 7);
    }

    // 1b. Lower-stacked secondary window vanishes after the topmost matches -> topmost wins.
    let harness = Harness::new();
    {
        let mut ui = harness.ui.lock().unwrap();
        ui.second_instance = true;
        ui.read_errors.push_back((
            7,
            ToolResult::error("closed").with_structured(json!({"code": "window_not_found"})),
        ));
    }
    let result = harness
        .run(json!({"steps": [
            {"set_value": {"app": "Demo", "role": "textfield", "name": "Email", "value": "ada"}, "timeout_ms": 0}
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert_eq!(harness.calls("set_value")[0]["window_id"], 11);

    // 2. All candidates vanish on the first poll -> retries cleanly instead of panicking or returning read_failed.
    let harness = Harness::new();
    {
        let mut ui = harness.ui.lock().unwrap();
        ui.bubble_open = true;
        ui.read_errors.push_back((
            9,
            ToolResult::error("closed").with_structured(json!({"code": "window_closed"})),
        ));
        ui.read_errors.push_back((
            7,
            ToolResult::error("closed").with_structured(json!({"code": "window_not_found"})),
        ));
    }
    let result = harness
        .run(json!({"steps": [
            {"click": {"app": "Demo", "role": "button", "name": "Next"}, "timeout_ms": 100}
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert_eq!(harness.calls("click")[0]["window_id"], 7);
    assert!(harness.calls("list_windows").len() >= 2);

    // 3. A non-gone refusal on a secondary window still aborts immediately with read_failed.
    let harness = Harness::new();
    {
        let mut ui = harness.ui.lock().unwrap();
        ui.second_instance = true;
        ui.read_errors.push_back((
            7,
            ToolResult::error("denied").with_structured(json!({"code": "permission_denied"})),
        ));
    }
    let result = harness
        .run(json!({"steps": [
            {"set_value": {"app": "Demo", "role": "textfield", "name": "Email", "value": "ada"}, "timeout_ms": 200}
        ]}))
        .await;
    assert_eq!(result.is_error, Some(true));
    assert_eq!(
        result.structured_content.as_ref().unwrap()["steps"][0]["code"],
        "read_failed"
    );
    assert!(harness.calls("set_value").is_empty());
    assert_eq!(harness.calls("list_windows").len(), 1, "not retried");

    // 4. An exact (pid, window_id) that is gone fails fast with read_failed instead of polling.
    let harness = Harness::new();
    harness.ui.lock().unwrap().read_errors.push_back((
        7,
        ToolResult::error("window_id 7 is not a live window")
            .with_structured(json!({"code": "window_id_not_found"})),
    ));
    let result = harness
        .run(json!({"steps": [
            {"click": {"pid": 42, "window_id": 7, "role": "button", "name": "Next"}, "timeout_ms": 500}
        ]}))
        .await;
    assert_eq!(
        result.structured_content.as_ref().unwrap()["steps"][0]["code"],
        "read_failed"
    );
    assert_eq!(harness.calls("get_window_state").len(), 1, "not retried");
}

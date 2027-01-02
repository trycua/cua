// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_contract::Platform;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::{io::Write, time::Duration};

use crate::{
    protocol::ToolResult,
    restrictions::PermissionMode,
    wire::{Operation, ToolDef, Wire},
};

/// A stand-in platform tool that records every call it receives and fails
/// when asked to (`{"fail": true}`, or `fail_message` with optional
/// `fail_structured` content).
struct Probe {
    def: ToolDef,
    calls: Arc<Mutex<Vec<Value>>>,
    pacings: Arc<Mutex<Vec<(String, crate::pacing::StepPacing)>>>,
}

impl Probe {
    async fn invoke(&self, args: Value) -> ToolResult {
        self.calls.lock().unwrap().push(args.clone());
        self.pacings
            .lock()
            .unwrap()
            .push((self.def.name.clone(), crate::pacing::current()));
        if let Some(message) = args["fail_message"].as_str() {
            let result = ToolResult::error(message.to_owned());
            return match args.get("fail_structured") {
                Some(structured) => result.with_structured(structured.clone()),
                None => result,
            };
        }
        if args["fail"] == true {
            ToolResult::error(format!("{} refused: probe asked to fail", self.def.name))
        } else if self.def.name == "set_value" {
            ToolResult::text("set_value done").with_structured(json!({
                "effect":"unverifiable", "committed":"unproven", "value":"private text"
            }))
        } else if self.def.name == "hover" {
            // Its producers attach their own record; nothing guesses one.
            let record = crate::os::DeliveryOutcome::untargeted(
                crate::action_record::ActionTransport::AgentCursorOverlay,
            )
            .record;
            ToolResult::text("hover done").with_action_record(record)
        } else {
            ToolResult::text(format!("{} done", self.def.name))
        }
    }
}

struct Harness {
    registry: Arc<Wire>,
    calls: std::collections::HashMap<&'static str, Arc<Mutex<Vec<Value>>>>,
    pacings: Arc<Mutex<Vec<(String, crate::pacing::StepPacing)>>>,
}

impl Harness {
    fn new() -> Self {
        let definitions = super::BATCHABLE_TOOLS
            .iter()
            .copied()
            .chain(["get_window_state"])
            .map(|name| {
                let def = ToolDef {
                    name: name.into(),
                    description: "probe".into(),
                    input_schema: json!({
                        "type": "object",
                        "properties": {
                            "pid": {"type": "integer"},
                            "window_id": {"type": "integer"},
                            "text": {"type": "string"},
                            "fail": {"type": "boolean"},
                            "fail_message": {"type": "string"},
                            "fail_structured": {"type": "object"},
                            "element_token": {"type": "string"},
                            "value": {"type": "string"},
                            "key": {"type": "string"},
                            "keys": {"type": "array", "items": {"type": "string"}, "minItems": 2},
                            "modifiers": {"type": "array", "items": {"type": "string"}},
                            "count": {"type": "integer", "minimum": 1},
                            "query": {"type": "string"},
                            "delivery_mode": {"type": "string"},
                            "path": {"type": "array", "items": {"type": "string"}},
                            "x1": {"type": "number"}, "y1": {"type": "number"},
                            "x2": {"type": "number"}, "y2": {"type": "number"},
                            "include_screenshot": {"type": "boolean"},
                            "since": {"type": "string"},
                            "direction": {"type": "string", "enum": ["up", "down", "left", "right"]},
                            "amount": {"type": "integer", "minimum": 1, "maximum": 50},
                            "x": {"type": "number"},
                            "y": {"type": "number"},
                            "button": crate::tool_schema::button_schema(),
                            "scope": crate::tool_schema::scope_schema(),
                            "target": {"type": "object"},
                            "full_output": {"type": "boolean"},
                            "max_elements": {"type": "integer", "minimum": 1}
                        },
                        "additionalProperties": false
                    }),
                    read_only: name == "get_window_state",
                    destructive: false,
                    idempotent: false,
                    open_world: false,
                };
                (name, def)
            });
        Self::with_definitions(definitions)
    }

    fn for_clicks(platform: Platform) -> Self {
        Self::with_definitions(
            [Operation::Click, Operation::Window].map(|op| (op.name(), op.definition(platform))),
        )
    }

    fn with_definitions(definitions: impl IntoIterator<Item = (&'static str, ToolDef)>) -> Self {
        let mut registry = Wire::for_batch_probes();
        let mut calls = std::collections::HashMap::new();
        let pacings: Arc<Mutex<Vec<(String, crate::pacing::StepPacing)>>> = Arc::default();
        for (name, def) in definitions {
            let log = Arc::new(Mutex::new(Vec::new()));
            calls.insert(name, log.clone());
            let probe = Arc::new(Probe {
                def,
                calls: log,
                pacings: pacings.clone(),
            });
            registry.register_handler(probe.def.clone(), move |args| {
                let p = probe.clone();
                async move { p.invoke(args).await }
            });
        }
        registry.mode = PermissionMode::Unrestricted;
        registry.register_session_tools();
        let registry = Arc::new(registry);
        Self {
            registry,
            calls,
            pacings,
        }
    }

    fn hits(&self, tool: &str) -> usize {
        self.calls[tool].lock().unwrap().len()
    }

    fn last(&self, tool: &str) -> Value {
        self.calls[tool]
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("tool was called")
    }

    async fn run(&self, args: Value) -> ToolResult {
        self.registry.invoke(super::RUN_STEPS_TOOL, args).await
    }
}

async fn restricted(harness: &Harness, tool: &str, args: Value, source: &str) -> ToolResult {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(source.as_bytes()).unwrap();
    let manifest = crate::restrictions::load_manifest(file.path()).unwrap();
    let mut wire = Wire::new();
    wire.mode = PermissionMode::Bounded;
    wire.narrow(&manifest);
    wire.register_session_tools();
    for (name, log) in &harness.calls {
        let def = harness.registry.get_def(name).unwrap().clone();
        let log = log.clone();
        wire.register_handler(def, move |args| {
            log.lock().unwrap().push(args);
            async { ToolResult::text("done") }
        });
    }
    wire.invoke(tool, args).await
}
fn text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|content| match content {
            crate::protocol::Content::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn every_step_but_the_last_is_paced_as_a_batched_step() {
    use crate::pacing::StepPacing::{Batched, Single};
    // Each batch that types uses its own pid: text input admission is a
    // process-wide per-pid lock, so parallel tests sharing one pid refuse
    // each other with `input_busy`.
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [
            {"tool": "click", "args": {"pid": 43, "window_id": 7}},
            {"tool": "type_text", "args": {"pid": 43, "text": "b"}},
            {"tool": "press_key", "args": {"pid": 43}},
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let pacings: Vec<_> = harness
        .pacings
        .lock()
        .unwrap()
        .iter()
        .map(|(tool, pacing)| (tool.clone(), *pacing))
        .collect();
    assert_eq!(
        pacings,
        vec![
            ("click".to_owned(), Batched),
            ("type_text".to_owned(), Batched),
            ("press_key".to_owned(), Single),
        ]
    );
}

#[tokio::test]
async fn live_receipts_survive_dispatch_without_changing_the_step_report() {
    let harness = Harness::new();
    let args = json!({"steps":[{"set_value":{"pid":43,"window_id":7,"value":"new"}}]});
    let plain = harness.run(args.clone()).await;
    let (observed, receipt) = super::with_step_result(async {
        let dispatch = crate::desktop_state::Dispatch::current();
        tokio::spawn(dispatch.scope(async move { harness.run(args).await }))
            .await
            .unwrap()
    })
    .await;
    assert_eq!(text(&observed), text(&plain));
    assert_eq!(observed.structured_content, plain.structured_content);
    let receipt = receipt.unwrap();
    assert_eq!(
        receipt.effect,
        cua_driver_contract::ActionEffect::Unverifiable
    );
    assert_eq!(
        receipt.committed,
        Some(cua_driver_contract::ActionCommit::Unproven)
    );
    assert!(receipt.summary.is_none());
    assert!(crate::desktop_state::Dispatch::current()
        .step_result
        .is_none());
}

#[tokio::test]
async fn an_observer_survives_one_step_batches_without_changing_the_wire_call() {
    use crate::pacing::StepPacing::{Batched, Single};
    let harness = Harness::new();
    let args = json!({"steps":[{"press_key":{"pid":43,"window_id":7}}]});
    crate::window_observation::with_observer(async {
        for _ in 0..4 {
            let result = harness.run(args.clone()).await;
            assert_ne!(result.is_error, Some(true), "{}", text(&result));
            assert!(harness.last("press_key").get("post_action_wait").is_none());
        }
    })
    .await;
    let result = harness.run(args).await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let actual: Vec<_> = harness
        .pacings
        .lock()
        .unwrap()
        .iter()
        .map(|(_, pacing)| *pacing)
        .collect();
    assert_eq!(actual, [Batched, Batched, Batched, Batched, Single]);
}

/// #5617: a step names a window id above 2^53 - 1 by the decimal string the
/// MCP boundary emitted for it; the step and the end observation of that
/// window both run against the exact `u64`.
#[tokio::test]
async fn a_decimal_string_window_id_in_a_step_addresses_the_exact_window() {
    const ID: u64 = 8_150_598_731_930_175_945;
    let harness = Harness::new();
    let result = harness
        .run(json!({
            "steps": [{"tool": "click", "args": {"pid": 46, "window_id": ID.to_string()}}],
            "observe": {},
        }))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert_eq!(harness.last("click")["window_id"].as_u64(), Some(ID));
    assert_eq!(
        harness.last("get_window_state")["window_id"].as_u64(),
        Some(ID)
    );
}

#[tokio::test]
async fn runs_steps_in_order_and_reports_each() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [
            {"tool": "set_value", "args": {"pid": 44, "window_id": 7, "text": "a"}},
            {"tool": "type_text", "args": {"pid": 44, "text": "b"}},
            {"tool": "press_key", "args": {"pid": 44}},
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let structured = result.structured_content.unwrap();
    assert_eq!(structured["ok"], true);
    assert_eq!(structured["executed"], 3);
    let tools: Vec<_> = structured["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| step["tool"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(tools, ["set_value", "type_text", "press_key"]);
    assert_eq!(structured["steps"][0]["committed"], "unproven");
    assert!(structured["steps"][0].get("value").is_none());
    assert!(structured["steps"][1].get("committed").is_none());
    assert_eq!(structured.get("observation"), None);
    assert_eq!(harness.hits("get_window_state"), 0, "no observe, no read");
}

#[tokio::test]
async fn stops_at_the_first_failure_and_still_observes() {
    let harness = Harness::new();
    let result = harness
        .run(json!({
            "steps": [
                {"tool": "click", "args": {"pid": 42, "window_id": 7}},
                {"tool": "set_value", "args": {"pid": 42, "window_id": 7, "fail": true}},
                {"tool": "press_key", "args": {"pid": 42}},
            ],
            "observe": {}
        }))
        .await;
    assert_eq!(result.is_error, Some(true));
    let structured = result.structured_content.clone().unwrap();
    assert_eq!(structured["failed_step"], 1);
    assert_eq!(structured["executed"], 2);
    assert_eq!(structured["steps"][1]["ok"], false);
    assert!(structured["steps"][1]["message"]
        .as_str()
        .unwrap()
        .contains("probe asked to fail"));
    assert_eq!(
        harness.hits("press_key"),
        0,
        "steps after the failure must not run"
    );
    assert!(text(&result).contains("step 2 of 3 failed"));
    assert_eq!(harness.hits("get_window_state"), 1);
    assert_eq!(structured["observation"]["ok"], true);
}

#[tokio::test]
async fn validates_every_step_before_running_any() {
    let harness = Harness::new();
    let cases = [
        (
            json!({"tool": "run_steps", "args": {}}),
            "cannot run in a batch",
        ),
        (
            json!({"tool": "click", "args": {"pid": "forty-two"}}),
            "invalid arguments",
        ),
        (
            json!({"tool": "click", "args": {"bogus": 1}}),
            "unknown argument bogus",
        ),
        (
            json!({"tool": "click", "args": {"_session_id": "x"}}),
            "reserved",
        ),
        (
            json!({"tool": "click", "args": {"session": "other"}}),
            "differs from the batch",
        ),
        (
            json!({"tool": "click", "extra": 1}),
            "unknown argument extra",
        ),
        (json!({}), "names no tool"),
        (json!({"click": {}, "press_key": {}}), "one action per step"),
        (json!({"tool": "click", "args": 5}), "must be an object"),
    ];
    for (bad, expected) in cases {
        let result = harness
            .run(json!({"steps": [
                {"tool": "click", "args": {"pid": 42}},
                {"tool": "press_key", "args": {"pid": 42}},
                bad.clone(),
            ]}))
            .await;
        assert_eq!(result.is_error, Some(true), "{bad}");
        let message = text(&result);
        assert!(message.contains("step 3"), "{bad}: {message}");
        assert!(message.contains(expected), "{bad}: {message}");
        assert_eq!(result.structured_content.unwrap()["code"], "invalid_batch");
    }
    assert_eq!(
        harness.hits("click"),
        0,
        "a rejected batch must execute nothing"
    );
    assert_eq!(harness.hits("press_key"), 0);
}

fn window_click(mut args: Value) -> Value {
    args["pid"] = json!(42);
    args["window_id"] = json!(7);
    args["x"] = json!(1);
    args["y"] = json!(2);
    args
}

fn flat_click(mut args: Value) -> Value {
    args["tool"] = json!("click");
    args
}

#[tokio::test]
async fn direct_and_batched_clicks_dispatch_the_same_count_and_hold() {
    for platform in [Platform::Linux, Platform::Windows, Platform::Macos] {
        let harness = Harness::for_clicks(platform);
        for (fields, count) in [
            (json!({"click_count": "3"}), Some(3)),
            (json!({"count": "3", "click_count": 3}), Some(3)),
            (json!({"count": 3, "click_count": "3"}), Some(3)),
            (json!({"count": " 2 "}), Some(2)),
            (json!({"count": null, "click_count": " 3 "}), Some(3)),
            (json!({"count": 2, "click_count": null}), Some(2)),
            (json!({"count": null}), None),
            (json!({"count": null, "click_count": null}), None),
            (json!({"hold": "down", "count": 1}), Some(1)),
            (json!({"hold": "down", "click_count": "1"}), Some(1)),
        ] {
            let args = window_click(fields);
            let direct = harness.registry.invoke("click", args.clone()).await;
            let shorthand = harness
                .run(json!({"steps": [{"click": args.clone()}]}))
                .await;
            let nested = harness
                .run(json!({"steps": [{"tool": "click", "args": args.clone()}]}))
                .await;
            let flat = harness
                .run(json!({"steps": [flat_click(args.clone())]}))
                .await;
            for result in [direct, shorthand, nested, flat] {
                assert_ne!(
                    result.is_error,
                    Some(true),
                    "{platform:?} {args}: {result:?}"
                );
            }
            let calls = std::mem::take(&mut *harness.calls["click"].lock().unwrap());
            assert_eq!(calls.len(), 4, "{platform:?} {args}");
            for call in calls {
                assert_eq!(
                    call.get("count").and_then(Value::as_u64),
                    count,
                    "{platform:?} {args}"
                );
                assert_eq!(call.get("hold"), args.get("hold"), "{platform:?} {args}");
                assert!(call.get("click_count").is_none(), "{platform:?} {args}");
            }
        }
    }
}

#[tokio::test]
async fn invalid_clicks_are_refused_before_any_batch_input() {
    const COUNT: &str =
        "click.count must be an integer from 1 to 3 (1 = single, 2 = double, 3 = triple click).";
    const CONFLICT: &str =
        "click accepts either `count` or `click_count` (1-3), not conflicting values.";
    const PRESS: &str = "click.hold requires one unmodified press.";
    for platform in [Platform::Linux, Platform::Windows, Platform::Macos] {
        let harness = Harness::for_clicks(platform);
        let first = window_click(json!({}));
        for (fields, reason) in [
            (json!({"count": "1", "click_count": 3}), CONFLICT),
            (json!({"count": 1, "click_count": "3"}), CONFLICT),
            (json!({"count": 0}), COUNT),
            (json!({"count": 4}), COUNT),
            (json!({"count": 3.0}), COUNT),
            (json!({"count": {}, "click_count": 3}), COUNT),
            (json!({"count": 3, "click_count": {}}), COUNT),
            (json!({"click_count": 0}), COUNT),
            (json!({"click_count": 3.0}), COUNT),
            (json!({"click_count": 4}), COUNT),
            (json!({"count": 3, "click_count": "3.0"}), COUNT),
            (json!({"hold": null}), "click.hold must be down or up."),
            (json!({"hold": "down", "count": 2}), PRESS),
            (json!({"hold": "down", "click_count": 2}), PRESS),
            (json!({"hold": "down", "count": null}), PRESS),
            (json!({"hold": "down", "click_count": null}), PRESS),
            (
                json!({"hold": "up", "count": 1, "click_count": null}),
                PRESS,
            ),
            (
                json!({"hold": "up", "count": null, "click_count": 1}),
                PRESS,
            ),
            (json!({"hold": "down", "action": null}), PRESS),
            (json!({"hold": "down", "modifier": null}), PRESS),
        ] {
            let args = window_click(fields);
            let direct = harness.registry.invoke("click", args.clone()).await;
            assert_eq!(direct.is_error, Some(true), "{platform:?} {args}");
            let refusal = direct.structured_content.unwrap();
            assert_eq!(refusal["code"], "invalid_arguments");
            assert_eq!(refusal["detail"], reason, "{platform:?} {args}");

            for step in [
                json!({"tool": "click", "args": args.clone()}),
                flat_click(args.clone()),
            ] {
                let batch = harness
                    .run(json!({"steps": [{"click": first}, step]}))
                    .await;
                assert_eq!(batch.is_error, Some(true), "{platform:?} {args}");
                let refusal = batch.structured_content.unwrap();
                assert_eq!(refusal["code"], "invalid_batch");
                assert_eq!(
                    refusal["detail"],
                    format!("click: {reason}"),
                    "{platform:?} {args}"
                );
                assert_eq!(refusal["failed_step"], 1);
                assert_eq!(refusal["executed"], 0);
                assert_eq!(harness.hits("click"), 0, "{platform:?} {args}");
            }
        }
    }
}

#[tokio::test]
async fn observe_coerces_a_string_image_dimension_before_validation() {
    let harness = Harness::for_clicks(Platform::Linux);
    let result = harness
        .run(json!({
            "steps": [{"click": window_click(json!({}))}],
            "observe": {"max_image_dimension": "1024"}
        }))
        .await;
    assert_ne!(result.is_error, Some(true), "{result:?}");
    assert_eq!(harness.hits("click"), 1);
    assert_eq!(
        harness.last("get_window_state")["max_image_dimension"],
        1024
    );
}

#[tokio::test]
async fn rejects_bad_batch_shapes() {
    let harness = Harness::new();
    for args in [
        json!({"steps": []}),
        json!({"steps": "click"}),
        json!({"steps": [{"tool": "click"}], "delay_ms": 5000}),
        json!({"steps": vec![json!({"tool": "click"}); super::MAX_STEPS + 1]}),
        json!({"steps": [{"tool": "click"}], "observe": {"pid": 1}}),
        json!({"steps": [{"tool": "click"}], "observe": {}}),
        json!({"steps": [{"tool": "click", "args": {"pid": 1, "window_id": 2}}], "observe": {"max_elements": 0}}),
    ] {
        let result = harness.run(args.clone()).await;
        assert_eq!(result.is_error, Some(true), "{args}");
    }
    assert_eq!(harness.hits("click"), 0);
}

#[tokio::test]
async fn observation_inherits_the_window_and_stays_bounded() {
    let harness = Harness::new();
    let result = harness
        .run(json!({
            "steps": [
                {"tool": "click", "args": {"pid": 45, "window_id": 7}},
                {"tool": "type_text", "args": {"pid": 45, "text": "x"}},
            ],
            "observe": {}
        }))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let observed = harness.last("get_window_state");
    assert_eq!(observed["pid"], 45);
    assert_eq!(observed["window_id"], 7);
    assert_eq!(observed["include_screenshot"], false);
    assert_eq!(
        observed["max_elements"], 250,
        "the plain-read budget, so `latest` finds it"
    );
    assert_eq!(
        observed["since"], "latest",
        "the observation is a diff by default"
    );

    harness
        .run(json!({
            "steps": [{"tool": "click", "args": {"pid": 42, "window_id": 7}}],
            "observe": {"pid": 1, "window_id": 2, "include_screenshot": true, "max_elements": 10}
        }))
        .await;
    let observed = harness.last("get_window_state");
    assert_eq!(observed["pid"], 1);
    assert_eq!(observed["include_screenshot"], true);
    assert_eq!(observed["max_elements"], 10);
    assert_eq!(
        harness.hits("get_window_state"),
        2,
        "exactly one read per batch"
    );
}

#[tokio::test(start_paused = true)]
async fn pauses_between_steps_but_not_after_the_last() {
    let harness = Harness::new();
    // Make contention deterministic. These exact-window probes must keep
    // their schedule even while another call owns the physical desktop.
    let _other_input = crate::lanes::DesktopCall::acquire().await.unwrap();
    let batch = harness.run(json!({"delay_ms": 120, "steps": [
        {"tool": "click", "args": {"pid": 42, "window_id": 7}},
        {"tool": "click", "args": {"pid": 42, "window_id": 7}},
        {"tool": "click", "args": {"pid": 42, "window_id": 7}},
    ]}));
    tokio::pin!(batch);

    // Poll without letting the runtime auto-advance to unrelated timers.
    // The first action is immediate; each following action needs a full pause.
    for completed in 1..3 {
        assert!(futures_util::poll!(batch.as_mut()).is_pending());
        assert_eq!(harness.hits("click"), completed);
        tokio::time::advance(Duration::from_millis(119)).await;
        assert!(futures_util::poll!(batch.as_mut()).is_pending());
        assert_eq!(harness.hits("click"), completed);
        tokio::time::advance(Duration::from_millis(1)).await;
    }

    let std::task::Poll::Ready(result) = futures_util::poll!(batch.as_mut()) else {
        panic!("the batch must return without a pause after the last action");
    };
    assert_eq!(harness.hits("click"), 3);
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
}

#[tokio::test]
async fn every_step_runs_in_the_batch_session() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"session": "batch-s1", "steps": [
            {"tool": "click", "args": {"pid": 42}},
            {"tool": "press_key", "args": {"pid": 42, "session": "batch-s1"}},
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    for tool in ["click", "press_key"] {
        let session = harness.last(tool)["session"].as_str().unwrap().to_owned();
        assert!(session.ends_with("batch-s1"), "{tool}: {session}");
    }
}

#[cfg(feature = "yaml")]
#[tokio::test]
async fn each_step_is_held_to_the_capability_manifest() {
    let harness = Harness::new();
    let manifest = "version: 2\nmode: bounded\nexpires_after: 1h\nidle_timeout: 30m\nallow:\n  tools: [run_steps, click]\n";
    let result = restricted(
        &harness,
        super::RUN_STEPS_TOOL,
        json!({"steps": [
            {"tool": "click", "args": {"pid": 42}},
            {"tool": "set_value", "args": {"pid": 42, "text": "secret"}},
            {"tool": "click", "args": {"pid": 42}},
        ]}),
        manifest,
    )
    .await;
    assert_eq!(result.is_error, Some(true));
    let message = text(&result);
    let structured = result.structured_content.unwrap();
    // The manifest scopes pid-targeted input to declared applications, and
    // none is declared: the very first step is refused by the same gate a
    // direct call meets, so nothing reaches any tool.
    assert_eq!(structured["failed_step"], 0, "{message}");
    assert!(message.contains("capability manifest"), "{message}");
    assert_eq!(harness.hits("click"), 0);
    assert_eq!(harness.hits("set_value"), 0, "later steps never run");
}

#[cfg(feature = "yaml")]
#[tokio::test]
async fn the_batch_itself_needs_the_manifest_to_allow_it() {
    let harness = Harness::new();
    let manifest = "version: 2\nmode: bounded\nexpires_after: 1h\nidle_timeout: 30m\nallow:\n  tools: [click]\n";
    let result = restricted(
        &harness,
        super::RUN_STEPS_TOOL,
        json!({"steps": [{"tool": "click", "args": {"pid": 42}}]}),
        manifest,
    )
    .await;
    assert_eq!(result.is_error, Some(true));
    assert_eq!(harness.hits("click"), 0);
}

#[cfg(feature = "yaml")]
#[tokio::test]
async fn a_manifest_that_allows_a_batch_still_checks_each_step() {
    let harness = Harness::new();
    let manifest = "version: 2\nmode: bounded\nexpires_after: 1h\nidle_timeout: 30m\nallow:\n  tools: [run_steps, click]\n";
    let result = restricted(
        &harness,
        super::RUN_STEPS_TOOL,
        json!({"steps": [{"tool": "click", "args": {"pid": 42, "window_id": 7}}]}),
        manifest,
    )
    .await;
    // The batch itself is allowed: the refusal comes from its first step,
    // whose pid the manifest does not declare.
    let message = text(&result);
    assert_eq!(
        result.structured_content.unwrap()["failed_step"],
        0,
        "{message}"
    );
}

#[tokio::test]
async fn observe_true_reads_a_diff_and_since_null_reads_in_full() {
    let harness = Harness::new();
    let step = json!([{"tool": "click", "args": {"pid": 42, "window_id": 7}}]);

    let result = harness.run(json!({"steps": step, "observe": true})).await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let observed = harness.last("get_window_state");
    assert_eq!(observed["window_id"], 7);
    assert_eq!(observed["since"], "latest");

    harness
        .run(json!({"steps": step, "observe": {"since": null}}))
        .await;
    assert!(harness.last("get_window_state").get("since").is_none());

    harness
        .run(json!({"steps": step, "observe": {"full_output": true}}))
        .await;
    assert!(harness.last("get_window_state").get("since").is_none());

    harness
        .run(json!({"steps": step, "observe": {"since": "s0000002a"}}))
        .await;
    assert_eq!(harness.last("get_window_state")["since"], "s0000002a");

    harness.run(json!({"steps": step, "observe": false})).await;
    assert_eq!(
        harness.hits("get_window_state"),
        4,
        "observe:false reads nothing"
    );
}

#[tokio::test]
async fn scroll_steps_accept_dx_dy_like_a_direct_call() {
    let harness = Harness::new();
    // The live-check shape: {"dy": 500} in a batch step.
    let result = harness
        .run(json!({"steps": [
            {"tool": "scroll", "args": {"pid": 1, "window_id": 2, "x": 600, "y": 500, "dy": 500}},
            {"tool": "scroll", "args": {"pid": 1, "window_id": 2, "x": 600, "y": 500, "dx": "-4"}},
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let calls = harness.calls["scroll"].lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        (calls[0]["direction"].clone(), calls[0]["amount"].clone()),
        (json!("down"), json!(5))
    );
    assert_eq!(
        (calls[1]["direction"].clone(), calls[1]["amount"].clone()),
        (json!("left"), json!(4))
    );
    assert!(calls
        .iter()
        .all(|c| c.get("dy").is_none() && c.get("dx").is_none()));

    let refused = harness
        .run(json!({"steps": [{"tool": "scroll", "args": {"pid": 1, "dx": 1, "dy": 1}}]}))
        .await;
    assert_eq!(refused.is_error, Some(true));
    assert!(
        text(&refused).contains("one axis per call"),
        "{}",
        text(&refused)
    );
    assert_eq!(harness.hits("scroll"), 2, "a refused batch runs nothing");
}

#[tokio::test]
async fn a_trailing_read_becomes_the_observation_and_any_other_read_is_refused() {
    let harness = Harness::new();
    let act = json!({"tool": "click", "args": {"pid": 7, "window_id": 3}});
    let read = |max: u64| {
        json!({"tool": "get_window_state",
            "args": {"pid": 7, "window_id": 3, "max_elements": max}})
    };
    let result = harness.run(json!({"steps": [act, act, read(70)]})).await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let structured = result.structured_content.unwrap();
    assert_eq!(structured["total"], 2, "the read is not counted as a step");
    assert_eq!(structured["observation"]["ok"], true);
    let observed = harness.last("get_window_state");
    assert_eq!(observed["max_elements"], 70);
    assert_eq!(observed["since"], "latest");

    // An explicit `observe` wins over the arguments of the read it merges with.
    let both = harness
        .run(json!({"steps": [act, read(40)],
            "observe": {"include_screenshot": true, "max_elements": 60}}))
        .await;
    assert_ne!(both.is_error, Some(true), "{}", text(&both));
    let observed = harness.last("get_window_state");
    assert_eq!(observed["max_elements"], 60);
    assert_eq!(observed["include_screenshot"], true);

    let (clicks, reads) = (harness.hits("click"), harness.hits("get_window_state"));
    for steps in [json!([act, read(40), act]), json!([read(40)])] {
        let refused = harness.run(json!({"steps": steps})).await;
        assert_eq!(refused.is_error, Some(true), "{steps}");
        assert!(
            text(&refused).contains("`get_window_state` cannot run in a batch"),
            "{}",
            text(&refused)
        );
        assert!(text(&refused).contains("pass `observe`"));
    }
    assert_eq!(harness.hits("click"), clicks);
    assert_eq!(harness.hits("get_window_state"), reads);
}

/// The batch neither finds targets nor polls for state, and says what to do
/// instead before it runs anything.
#[tokio::test]
async fn target_lookup_and_state_checks_are_refused_before_anything_runs() {
    let harness = Harness::new();
    let act = json!({"tool": "click", "args": {"pid": 7, "window_id": 3}});
    for (step, expected) in [
        (
            json!({"click": {"pid": 7, "role": "button", "name": "Save"}}),
            "pass the row's element_token",
        ),
        (
            json!({"tool": "click", "args": {"app": "Notes", "x": 1, "y": 1}}),
            "unknown argument app",
        ),
        (
            json!({"wait_for": {"text": "Ready"}}),
            "`wait_for` is not supported",
        ),
        (
            json!({"tool": "click", "args": {"pid": 7}, "expect": [{"text": "Saved"}]}),
            "`expect` is not supported",
        ),
    ] {
        let result = harness.run(json!({"steps": [act, step]})).await;
        assert_eq!(result.is_error, Some(true), "{step}");
        let message = text(&result);
        assert!(message.contains("step 2"), "{step}: {message}");
        assert!(message.contains(expected), "{step}: {message}");
    }
    assert_eq!(harness.hits("click"), 0);
    let result = harness.run(json!({"app": "Notes", "steps": [act]})).await;
    assert_eq!(result.is_error, Some(true), "{}", text(&result));
    assert_eq!(harness.hits("click"), 0);
}

#[tokio::test]
async fn a_token_names_the_window_when_the_batch_gives_only_a_pid() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"pid": 42, "steps": [
            {"tool": "click", "args": {"element_token": "s00000001:3"}},
            {"tool": "press_key", "args": {"key": "return"}},
        ], "observe": {}}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    for tool in ["click", "press_key", "get_window_state"] {
        let call = harness.last(tool);
        assert_eq!((&call["pid"], &call["window_id"]), (&json!(42), &json!(9)));
    }
}

#[tokio::test]
async fn click_step_refuses_null_target_and_button_five() {
    let harness = Harness::new();
    let target = harness
        .run(json!({"steps": [{"click": {"x": 1, "y": 2, "target": null}}]}))
        .await;
    assert_eq!(target.is_error, Some(true));
    assert!(text(&target).contains("/target"), "{}", text(&target));
    let refused = harness
        .run(json!({"steps": [{"click": {"x": 1, "y": 2, "button": 5}}]}))
        .await;
    assert_eq!(refused.is_error, Some(true));
    assert!(text(&refused).contains("/button"), "{}", text(&refused));
}

#[tokio::test]
async fn a_desktop_click_skips_inheritance_without_forgetting_the_tokens_window() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [
            {"click": {"element_token": "s00000001:3", "button": "right"}},
            {"click": {"scope": "desktop", "x": 1150, "y": 242}},
            {"press_key": {"key": "return"}},
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let click = harness.last("click");
    assert_eq!(click["scope"], "desktop");
    assert_eq!(click["x"], 1150);
    assert_eq!(click["y"], 242);
    assert!(click.get("pid").is_none());
    assert!(click.get("window_id").is_none());
    let key = harness.last("press_key");
    assert_eq!(key["pid"], 42);
    assert_eq!(key["window_id"], 9);
}

// #8090: a step's own typed window target names its window; the batch's
// window and an earlier step's window must not be added beside it.
#[tokio::test]
async fn a_typed_window_target_step_ignores_the_batch_window() {
    let harness = Harness::new();
    let result = harness
        .run(json!({
            "pid": 4090,
            "window_id": 7,
            "steps": [{"tool": "press_key", "args": {
                "target": {"kind": "window", "pid": 4090, "window_id": 7},
                "key": "s", "modifiers": ["ctrl"],
            }}],
        }))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let call = harness.last("press_key");
    assert_eq!(call["pid"], 4090);
    assert_eq!(call["window_id"], 7);
    assert_eq!(call["scope"], "window");
}

#[tokio::test]
async fn a_typed_window_target_step_after_a_token_step_runs() {
    let harness = Harness::new();
    let result = harness
        .run(json!({
            "steps": [
                {"tool": "click", "args": {"element_token": "s00000001:3"}},
                {"tool": "press_key", "args": {
                    "target": {"kind": "window", "pid": 4091, "window_id": 8},
                    "key": "s", "modifiers": ["ctrl"],
                }},
            ],
            "observe": {},
        }))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert_eq!(harness.hits("click"), 1);
    let call = harness.last("press_key");
    assert_eq!(call["pid"], 4091);
    assert_eq!(call["window_id"], 8);
    // The end read looks at the window the last step targeted.
    let observed = harness.last("get_window_state");
    assert_eq!(observed["pid"], 4091);
    assert_eq!(observed["window_id"], 8);
}

#[cfg(test)]
#[path = "reliability_tests.rs"]
mod reliability_tests;

// The Linux runtime historically accepts JSON numbers for set_value. The
// provider-facing string schema must not narrow direct or batched calls.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn numeric_set_value_matches_direct_and_batched_string_arguments() {
    for value in [
        json!(0),
        json!(-12),
        json!(4.5),
        json!(18446744073709551615u64),
    ] {
        let expected = Value::String(value.to_string());
        let harness = Harness::new();
        harness
            .registry
            .invoke("set_value", json!({"pid": 42, "value": value}))
            .await;
        assert_eq!(harness.last("set_value")["value"], expected);
        let result = harness
            .run(json!({"steps": [{
                "tool": "set_value", "args": {"pid": 42, "value": value}
            }]}))
            .await;
        assert_ne!(result.is_error, Some(true), "{}", text(&result));
        assert_eq!(harness.hits("set_value"), 2);
        assert_eq!(harness.last("set_value")["value"], expected);
    }
    // A numeric field with the same name on another tool is not rewritten.
    let unrelated = Harness::new();
    unrelated
        .registry
        .invoke("type_text", json!({"value": 4.5}))
        .await;
    assert_eq!(unrelated.last("type_text")["value"], json!(4.5));
    // Text must remain byte-for-byte unchanged, even when it looks numeric.
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [{
            "tool": "set_value", "args": {"pid": 42, "value": " 004.50 "}
        }]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert_eq!(harness.last("set_value")["value"], " 004.50 ");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn non_scalar_set_value_is_rejected_before_any_batch_action() {
    for value in [Value::Null, json!(true), json!([]), json!({})] {
        let harness = Harness::new();
        let result = harness
            .run(json!({"steps": [
                {"tool": "set_value", "args": {"pid": 42, "value": "valid"}},
                {"tool": "set_value", "args": {"pid": 42, "value": value}}
            ]}))
            .await;
        let structured = result.structured_content.as_ref().unwrap();
        assert_eq!(structured["code"], "invalid_batch");
        assert_eq!(structured["executed"], 0);
        assert_eq!(structured["failed_step"], 1);
        assert!(structured["detail"]
            .as_str()
            .unwrap()
            .starts_with("set_value: invalid arguments at /value:"));
        assert_eq!(harness.hits("set_value"), 0);
    }
}

#[tokio::test]
async fn a_token_only_batch_observes_the_tokens_window() {
    let harness = Harness::new();
    for observe in [json!({}), json!(true)] {
        let result = harness
            .run(json!({"steps": [
                {"tool": "click", "args": {"element_token": "s00000001:38"}},
                {"tool": "press_key", "args": {"key": "return"}},
            ], "observe": observe}))
            .await;
        assert_ne!(result.is_error, Some(true), "{}", text(&result));
        let read = harness.last("get_window_state");
        assert_eq!(read["pid"], 42);
        assert_eq!(read["window_id"], 9);
    }
    // The next step inherits the token's window as well.
    assert_eq!(harness.last("press_key")["pid"], 42);
}

#[tokio::test]
async fn a_stale_token_still_gives_observe_no_window() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [
            {"tool": "click", "args": {"element_token": "s000000ff:3"}},
        ], "observe": {}}))
        .await;
    assert_eq!(result.is_error, Some(true));
    assert!(
        text(&result).contains("`pid` and `window_id` are required"),
        "{}",
        text(&result)
    );
    assert_eq!(
        harness.hits("click"),
        0,
        "a rejected batch executes nothing"
    );
}

#[tokio::test]
async fn a_flat_step_means_the_same_as_the_nested_form() {
    let nested = Harness::new();
    let flat = Harness::new();
    let nested_result = nested
        .run(json!({"steps": [
            {"tool": "press_key", "args": {"pid": 42, "key": "s", "modifiers": ["cmd"]}},
            {"tool": "press_key", "args": {"pid": 42, "key": "return"}},
        ]}))
        .await;
    let flat_result = flat
        .run(json!({"steps": [
            {"tool": "press_key", "pid": 42, "key": "s", "modifiers": ["cmd"]},
            {"tool": "press_key", "pid": 42, "key": "return"},
        ]}))
        .await;
    assert_ne!(
        nested_result.is_error,
        Some(true),
        "{}",
        text(&nested_result)
    );
    assert_ne!(flat_result.is_error, Some(true), "{}", text(&flat_result));
    let args_of = |harness: &Harness, tool: &str| {
        let mut args = harness.last(tool);
        let object = args.as_object_mut().unwrap();
        object.retain(|key, _| !key.starts_with('_'));
        args
    };
    assert_eq!(args_of(&flat, "press_key"), args_of(&nested, "press_key"));
    assert_eq!(args_of(&flat, "press_key"), args_of(&nested, "press_key"));
}

#[tokio::test]
async fn args_mixed_with_a_stray_field_is_still_refused() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [
            {"tool": "press_key", "args": {"pid": 42}, "key": "return"},
        ]}))
        .await;
    assert_eq!(result.is_error, Some(true));
    assert!(
        text(&result).contains("unknown field `key`"),
        "{}",
        text(&result)
    );
    assert_eq!(harness.hits("press_key"), 0);
}

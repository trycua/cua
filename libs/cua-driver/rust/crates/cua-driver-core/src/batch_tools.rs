// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `run_steps`: run an ordered list of existing action tools in one call.
//!
//! The tool owns no input logic and finds nothing. Every step is dispatched
//! through the same [`Session::run`] pipeline a direct call uses, inside
//! the batch's own authorization scope. Policy, permission mode, capability
//! manifest, protected-resource consent, desktop coordination and recording
//! therefore run once per step exactly as for a single call, and a batch
//! cannot reach any tool or argument that a single call could not. The batch
//! itself is up-front validation, an ordered loop and one optional read.

use std::collections::btree_map::{BTreeMap, Entry};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::time::Instant;

use crate::{
    command::DeliveryMode,
    desktop_state::Dispatch,
    driver::Session,
    os::Os,
    protocol::{Content, ToolResult},
    wire::ToolDef,
};

/// Public name of the batch tool.
pub const RUN_STEPS_TOOL: &str = "run_steps";

/// A live action dispatches one step through the SDK. Keep its typed outcome
/// across the SDK executor hop without extending the run_steps wire report or
/// having the caller infer delivery from the platform's prose.
pub async fn with_step_result<F: std::future::Future>(
    future: F,
) -> (F::Output, Option<cua_driver_contract::ActionResult>) {
    let mut dispatch = Dispatch::current();
    let result = Arc::new(OnceLock::new());
    dispatch.step_result = Some(result.clone());
    let output = dispatch.scope(future).await;
    (output, result.get().cloned())
}

/// Action tools a batch may run. Observation tools are deliberately absent:
/// the batch has exactly one optional observation, at the end.
pub const BATCHABLE_TOOLS: &[&str] = &[
    "click",
    "hover",
    "set_value",
    "type_text",
    "press_key",
    "scroll",
    "drag",
];

/// Most steps one call may carry. Keeps a batch inside client call timeouts.
pub const MAX_STEPS: usize = 64;
/// Longest pause between two steps.
pub const MAX_DELAY_MS: u64 = 2_000;
/// Wall-time budget for one batch. Keeps it inside client call timeouts.
pub const MAX_BATCH_MS: u64 = 60_000;
/// Default `max_elements` for the end-of-batch observation: the same budget as
/// a plain read, so its automatic `since` diff finds that read as a baseline.
const DEFAULT_OBSERVE_MAX_ELEMENTS: usize = crate::window_state_view::DEFAULT_MAX_ELEMENTS;
const OBSERVE_TOOL: &str = "get_window_state";
/// Step fields of the removed per-step checks, refused by name.
const REMOVED_STEP_KEYS: &[&str] = &["wait_for", "expect", "timeout_ms"];
const MESSAGE_LIMIT: usize = 300;
/// Most text characters a failed batch returns. MCP clients cut long error
/// results to their first line or so (Claude Code keeps ~100 characters of
/// an error over ~4 000), which hid why a step failed behind the read that
/// followed it. The step report goes first and whole; the read is trimmed.
const ERROR_TEXT_BUDGET: usize = 3_500;

pub(crate) fn def() -> ToolDef {
    ToolDef {
        name: RUN_STEPS_TOOL.into(),
        description: "Run up to 64 known actions in order (60 s total). Each step takes the same \
            arguments and safeguards as a direct call. All steps are checked before the first one \
            runs, and the batch stops at the first action that fails. Add `observe:{}` for a final \
            window diff, even with one action. A final get_window_state step becomes the \
            observation.\n\
            \n\
            Take each `element_token` from the read before the batch. For a control that an earlier \
            step reveals, end the batch there, read the window and send another batch. A step that \
            names no window runs in the batch's `pid` and `window_id`, or in the window an earlier \
            step named. With `scope:\"desktop\"` it acts on the desktop instead.\n\
            For example, \
            {\"pid\":42,\"window_id\":7,\"steps\":[{\"tool\":\"set_value\",\"args\":{\"element_token\":\"s0000002a:3\",\"value\":\"Lima\"}},{\"tool\":\"press_key\",\"args\":{\"key\":\"enter\"}}],\"observe\":{}}"
            .into(),
        input_schema: json!({
            "type": "object",
            "required": ["steps"],
            "properties": {
                "steps": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MAX_STEPS,
                    "description": "Ordered {tool,args}, {tool,...args} or {<tool>:args} steps.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "tool": { "type": "string", "enum": BATCHABLE_TOOLS, "description": "Action tool to run." },
                            "args": { "type": "object", "description": "Arguments for that tool, as in a direct call. pid and window_id may be left to the batch." }
                        },
                        "additionalProperties": true
                    }
                },
                "delay_ms": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": MAX_DELAY_MS,
                    "description": "Pause between steps in milliseconds (not after the last). Default 0."
                },
                "pid": {
                    "type": "integer",
                    "description": "Default pid for steps that name no window."
                },
                "window_id": {
                    "type": "integer",
                    "description": "Default window_id for steps that name no window, with `pid`."
                },
                "delivery_mode": {
                    "type": "string",
                    "enum": ["background", "foreground"],
                    "description": "Default delivery_mode for steps whose tool takes one and that set none."
                },
                "foreground_fallback": {
                    "type": "boolean",
                    "description": "If background input is refused as unsupported, retry once in the foreground. Activates the window and may move the pointer. Default false."
                },
                "observe": {
                    "type": "object",
                    "description": "Arguments for one final get_window_state. {} reads the last window with since=\"latest\", include_screenshot=false and max_elements=250. Use since=null for a full read or include_screenshot=true for an image. Omit to skip."
                }
            },
            "additionalProperties": false
        }),
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: true,
    }
}

pub(crate) fn parse(registry: &Session<impl Os>, args: &Value) -> Result<Plan, ToolResult> {
    Plan::parse(registry, args).map_err(|(step, detail)| {
        let location = step.map_or(String::new(), |index| {
            format!("step {} of the batch: ", index + 1)
        });
        ToolResult::error(format!(
            "run_steps rejected before running anything: {location}{detail}"
        ))
        .with_structured(json!({
            "ok": false,
            "code": "invalid_batch",
            "executed": 0,
            "failed_step": step,
            "detail": detail,
        }))
    })
}
/// Why a batch is refused, and the step at fault.
type PlanError = (Option<usize>, String);

fn batch_error(message: impl Into<String>) -> PlanError {
    (None, message.into())
}

/// The window a step runs in. `window_id` is unknown when only a pid was given.
#[derive(Clone, Copy)]
struct Window {
    pid: i64,
    window_id: Option<u64>,
    explicit_window_id: bool,
}

impl Window {
    /// The `pid`/`window_id` pair of a batch, a step or a typed target.
    fn named_by(args: &Value) -> Option<Self> {
        let window_id = args["window_id"].as_u64();
        Some(Self {
            pid: args["pid"].as_i64()?,
            window_id,
            explicit_window_id: window_id.is_some_and(|id| id > 0),
        })
    }
}

struct Step {
    tool: &'static str,
    /// The complete arguments of the direct call this step is.
    args: Value,
    window: Option<Window>,
    explicit_window_id: bool,
}

impl Step {
    /// Only share focus for an explicit foreground delivery to an exact window.
    /// Each step still resolves and validates its live target before sending.
    fn foreground_window(&self) -> Option<crate::desktop_state::Window> {
        if !DeliveryMode::from_args(&self.args).is_foreground() {
            return None;
        }
        let window = Window::named_by(&self.args).or(self.window)?;
        Some(crate::desktop_state::Window {
            pid: window.pid.try_into().ok()?,
            id: window.window_id.filter(|&id| id != 0)?,
        })
    }
}

pub(crate) struct Plan {
    steps: Vec<Step>,
    delay: Duration,
    /// The batch's own `pid` and `window_id`.
    window: Option<Window>,
    observe: Option<Map<String, Value>>,
    /// Retry a step refused for background delivery once in the foreground.
    foreground_fallback: bool,
}

impl Plan {
    fn parse(registry: &Session<impl Os>, args: &Value) -> Result<Self, PlanError> {
        let raw_steps = args["steps"]
            .as_array()
            .filter(|steps| (1..=MAX_STEPS).contains(&steps.len()))
            .ok_or_else(|| {
                batch_error(format!(
                    "`steps` must be an array of 1 to {MAX_STEPS} items"
                ))
            })?;
        let delay_ms = match &args["delay_ms"] {
            Value::Null => 0,
            value => value
                .as_u64()
                .filter(|ms| *ms <= MAX_DELAY_MS)
                .ok_or_else(|| {
                    batch_error(format!("`delay_ms` must be an integer 0 to {MAX_DELAY_MS}"))
                })?,
        };
        let delivery = &args["delivery_mode"];
        if !delivery.is_null() && delivery != "background" && delivery != "foreground" {
            return Err(batch_error(
                "`delivery_mode` must be \"background\" or \"foreground\"",
            ));
        }
        let foreground_fallback = match &args["foreground_fallback"] {
            Value::Null => false,
            value => value
                .as_bool()
                .ok_or_else(|| batch_error("`foreground_fallback` must be true or false"))?,
        };
        // The trusted label the dispatcher recorded for this call's public
        // session. Every step runs in that one session.
        let session = args["session"].as_str();

        // The read a batch ends with is what `observe` is for. Explicit
        // `observe` arguments win over that step's own.
        let mut raw_steps = raw_steps.as_slice();
        let mut observe = match &args["observe"] {
            Value::Null | Value::Bool(false) => None,
            Value::Bool(true) => Some(Map::new()),
            Value::Object(fields) => Some(fields.clone()),
            _ => {
                return Err(batch_error(
                    "`observe` must be an object of get_window_state arguments",
                ))
            }
        };
        if let [rest @ .., last] = raw_steps {
            if let Ok((OBSERVE_TOOL, read)) = split_step(last) {
                if !rest.is_empty() {
                    let mut fields = read.as_object().cloned().unwrap_or_default();
                    fields.extend(observe.unwrap_or_default());
                    observe = Some(fields);
                    raw_steps = rest;
                }
            }
        }

        let window = Window::named_by(args);
        let mut inherited = window;
        let mut steps = Vec::with_capacity(raw_steps.len());
        let mut validators = BTreeMap::new();
        for (index, raw) in raw_steps.iter().enumerate() {
            let step = parse_step(
                registry,
                raw,
                session,
                delivery,
                &mut inherited,
                &mut validators,
            )
            .map_err(|message| (Some(index), message))?;
            steps.push(step);
        }
        let has_window = steps
            .iter()
            .filter_map(|step| step.window)
            .chain(window)
            .any(|window| window.window_id.is_some());
        let observe = observe
            .map(|fields| parse_observe(registry, fields, has_window, session))
            .transpose()
            .map_err(|message| batch_error(format!("observe: {message}")))?;
        Ok(Self {
            steps,
            delay: Duration::from_millis(delay_ms),
            window,
            observe,
            foreground_fallback,
        })
    }

    pub(crate) async fn run(self, registry: &Session<impl Os>) -> Batch {
        let total = self.steps.len();
        let started = Instant::now();
        let mut reports = Vec::with_capacity(total);
        let mut failed_step = None;
        let mut window = self.window;
        let mut previous = None;
        for (index, step) in self.steps.iter().enumerate() {
            let foreground = step.foreground_window();
            let next = self.steps.get(index + 1).and_then(Step::foreground_window);
            if index > 0 && !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            window = step.window.filter(|w| w.window_id.is_some()).or(window);
            let report = if started.elapsed() >= Duration::from_millis(MAX_BATCH_MS) {
                let message = format!(
                    "the batch used its {} s budget before this step",
                    MAX_BATCH_MS / 1000
                );
                StepReport {
                    tool: step.tool,
                    index,
                    ok: false,
                    phase: Some("time_budget"),
                    message,
                    committed: None,
                    delivery_fallback: None,
                    details: Map::from_iter([("code".into(), Value::from("time_budget"))]),
                }
            } else {
                // Mark position only. A continuous observer survives the
                // final step, including a one-element batch.
                let pacing = if index + 1 < total {
                    crate::pacing::StepPacing::Batched
                } else {
                    crate::pacing::StepPacing::Single
                };
                let mut dispatch = Dispatch::current();
                dispatch.step = Some(pacing);
                dispatch.shared_foreground =
                    foreground.filter(|_| foreground == previous || foreground == next);
                let step = run_step(registry, index, step, self.foreground_fallback);
                dispatch.scope(step).await
            };
            // Return the previous window before a delay on a different target.
            // The outer request owns the final handback, including on drop.
            if index + 1 < total {
                Dispatch::current().yield_foreground_unless(next);
            }
            previous = foreground;
            let ok = report.ok;
            reports.push(report);
            if !ok {
                failed_step = Some(index);
                break;
            }
        }

        let observed = match self.observe {
            Some(args) => Some(observe(registry, args, window).await),
            None => None,
        };
        Batch {
            total,
            reports,
            failed_step,
            observed,
        }
    }
}

/// A step reports only delivery and failure evidence. The action payload
/// (which can include typed text and screenshots) stays out of the batch.
#[derive(serde::Serialize)]
struct StepReport {
    index: usize,
    tool: &'static str,
    ok: bool,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    committed: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    phase: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delivery_fallback: Option<&'static str>,
    #[serde(flatten)]
    details: Map<String, Value>,
}
pub struct Batch {
    total: usize,
    reports: Vec<StepReport>,
    failed_step: Option<usize>,
    observed: Option<ToolResult>,
}
impl Batch {
    pub(crate) fn render(self) -> ToolResult {
        let Self {
            total,
            reports,
            failed_step,
            ..
        } = self;
        let mut lines = vec![String::new()];
        for step in &reports {
            let label = format!("{}. {}", step.index + 1, step.tool);
            let message = &step.message;
            lines.push(match step.phase {
                Some(phase) => {
                    let mut error = format!("{label} ERROR ({phase}): {message}");
                    if let Some(reason) = step.details.get("reason").and_then(Value::as_str) {
                        error.push_str(&format!(" (reason: {reason})"))
                    }
                    error
                }
                None if message.is_empty() => format!("{label} ok"),
                None => format!("{label} ok: {message}"),
            })
        }
        let executed = reports.len();
        lines[0] = match failed_step {
            None => format!("run_steps: {total}/{total} steps ok"),
            Some(index) => format!(
                "run_steps: step {} of {total} failed; {index} step(s) ran before it, {} not run",
                index + 1,
                total - executed
            ),
        };
        let mut structured = json!({
            "ok": failed_step.is_none(),
            "total": total,
            "executed": executed,
            "failed_step": failed_step,
            "steps": reports,
        });

        // One observation at the end, also after a failure so the caller can
        // see where the app was left.
        let mut content = Vec::new();
        if let Some(result) = self.observed {
            let (report, line, read) = observation(result);
            structured["observation"] = report;
            lines.push(line);
            content = read;
        }
        content.insert(0, Content::text(lines.join("\n")));
        if failed_step.is_some() {
            fit_error_text(&mut content, ERROR_TEXT_BUDGET);
        }
        ToolResult {
            content,
            is_error: failed_step.map(|_| true),
            structured_content: Some(structured),
            ..Default::default()
        }
    }
}

/// A step and an optional foreground retry are separately admitted.
async fn run_step(
    registry: &Session<impl Os>,
    index: usize,
    step: &Step,
    foreground_fallback: bool,
) -> StepReport {
    let mut result = registry
        .run_step(step.tool, step.args.clone(), step.explicit_window_id)
        .await;
    let refused_in_background = result.is_error == Some(true)
        && wants_foreground(&result)
        && DeliveryMode::from_args(&step.args).allows_escalation()
        && accepts(registry, step.tool, "delivery_mode");
    let fell_back = refused_in_background && foreground_fallback;
    if fell_back {
        let mut retry = step.args.clone();
        retry["delivery_mode"] = json!("foreground");
        result = registry
            .run_step(step.tool, retry, step.explicit_window_id)
            .await;
    }
    if let (Some(slot), Some(record)) = (Dispatch::current().step_result, &result.action_record) {
        if let Ok(action) = record.public_result() {
            let _ = slot.set(action);
        }
    }

    let ok = result.is_error != Some(true);
    let mut message = bounded_message(&result);
    if fell_back && ok {
        message.push_str("; background delivery was refused, so it ran in the foreground");
    } else if fell_back {
        message =
            format!("background delivery was refused, and the foreground retry failed: {message}");
    } else if refused_in_background {
        message.push_str(&format!(
            " To run it, send the batch again from step {} with \"delivery_mode\":\"foreground\" \
             on this step, or set \"foreground_fallback\":true on run_steps (the window is \
             activated and the pointer may move).",
            index + 1
        ));
    }
    let mut details = Map::new();
    if !ok {
        if let Some(Value::Object(mut data)) = result.structured_content {
            for key in ["code", "hint", "next_call", "reason"] {
                if let Some(value) = data.remove(key) {
                    details.insert(key.into(), value);
                }
            }
        }
    }
    StepReport {
        index,
        tool: step.tool,
        ok,
        message,
        details,
        committed: result
            .action_record
            .filter(|_| ok)
            .and_then(|record| record.committed)
            .map(|commit| commit.as_wire()),
        phase: (!ok).then_some("action"),
        delivery_fallback: fell_back.then_some("foreground"),
    }
}

/// Read the window the batch ended in: the report, its line and the content.
async fn observe(
    registry: &Session<impl Os>,
    mut args: Map<String, Value>,
    window: Option<Window>,
) -> ToolResult {
    if !(args.contains_key("pid") && args.contains_key("window_id")) {
        if let Some((window, window_id)) = window.and_then(|w| Some((w, w.window_id?))) {
            args.entry("pid").or_insert(json!(window.pid));
            args.entry("window_id").or_insert(json!(window_id));
        }
    }
    registry
        .run_step(OBSERVE_TOOL, Value::Object(args), false)
        .await
}

fn observation(result: ToolResult) -> (Value, String, Vec<Content>) {
    if result.is_error == Some(true) {
        let message = bounded_message(&result);
        let line = format!("observation: {OBSERVE_TOOL} ERROR: {message}");
        let report = json!({"ok": false, "tool": OBSERVE_TOOL, "message": message});
        return (report, line, Vec::new());
    }
    let mut report = json!({"ok": true, "tool": OBSERVE_TOOL});
    let mut line = format!("observation: {OBSERVE_TOOL} ok (below)");
    if let Some(state) = result.structured_content {
        if let Some(summary) = observation_summary(&state) {
            line = format!("observation: {summary} (below)");
            report["summary"] = json!(summary);
        }
        report["state"] = state;
    }
    (report, line, result.content)
}

/// One line saying what the end-of-batch read found.
fn observation_summary(state: &Value) -> Option<String> {
    let since = state["since"].as_str().unwrap_or("");
    Some(match state["since_status"].as_str()? {
        "diff" => {
            let count = |key| state["diff_counts"][key].as_u64().unwrap_or(0);
            format!(
                "changed since {since}: {} added, {} changed, {} removed",
                count("added"),
                count("changed"),
                count("removed")
            )
        }
        "no_change" => format!("no change since {since}"),
        _ => "full read (no usable earlier read of this window to diff against)".to_owned(),
    })
}

/// The tool and arguments of a step: `{tool, args}`, the flat
/// `{tool, ...args}` or the shorthand `{<tool>: args}`.
fn split_step(raw: &Value) -> Result<(&str, Value), String> {
    let object = raw
        .as_object()
        .ok_or("must be an object: {tool, args} or {<tool>: args}")?;
    if let Some(key) = REMOVED_STEP_KEYS
        .iter()
        .find(|key| object.contains_key(**key))
    {
        return Err(format!(
            "`{key}` is not supported: a step only acts. End the batch here, then check the \
             window with `observe` or get_window_state"
        ));
    }
    // An extra field that is empty (`"args2": {}`, `null`) says nothing.
    let mut fields = object.iter().filter(|(key, value)| {
        !matches!(key.as_str(), "tool" | "args")
            && !value.is_null()
            && (object.get("tool").is_none() || value.as_object().is_none_or(|v| !v.is_empty()))
    });
    let args = object.get("args").filter(|args| !args.is_null());
    let (name, args) = match (object.get("tool"), args) {
        (Some(tool), args) => {
            let tool = tool.as_str().ok_or("`tool` must be a string")?;
            match (args, fields.next()) {
                (Some(args), None) => (tool, args.clone()),
                (Some(_), Some((extra, _))) => {
                    return Err(format!(
                        "unknown field `{extra}` beside `args`; put every argument inside \
                         `args`, or drop `args` and write them beside `tool`"
                    ))
                }
                (None, first) => {
                    let flat = first.into_iter().chain(fields);
                    (tool, flat.map(|(k, v)| (k.clone(), v.clone())).collect())
                }
            }
        }
        (None, args) => match (fields.next(), fields.next()) {
            (Some((tool, value)), None) if args.is_none() => (tool.as_str(), value.clone()),
            (None, _) => return Err("names no tool: give {tool, args} or {<tool>: args}".into()),
            _ => return Err("one action per step: give {tool, args} or {<tool>: args}".into()),
        },
    };
    if !args.is_object() {
        return Err("`args` must be an object".into());
    }
    Ok((name, args))
}

/// Turn one step into the complete arguments of a direct call and check them.
fn parse_step(
    registry: &Session<impl Os>,
    raw: &Value,
    session: Option<&str>,
    delivery: &Value,
    inherited: &mut Option<Window>,
    validators: &mut Validators,
) -> Result<Step, String> {
    let (name, mut args) = split_step(raw)?;
    let tool = BATCHABLE_TOOLS
        .iter()
        .copied()
        .find(|tool| *tool == name)
        .ok_or_else(|| {
            format!(
                "`{name}` cannot run in a batch; allowed tools: {}. To read the window after the \
                 last step, pass `observe`",
                BATCHABLE_TOOLS.join(", ")
            )
        })?;
    prepare_args(registry, tool, &mut args, session).map_err(|e| format!("{tool}: {e}"))?;
    if !delivery.is_null() && accepts(registry, tool, "delivery_mode") {
        let fields = args.as_object_mut().expect("object");
        fields.entry("delivery_mode").or_insert(delivery.clone());
    }
    let own_explicit_window = args
        .get("window_id")
        .and_then(Value::as_u64)
        .is_some_and(|id| id > 0);
    let window = bind_window(registry, &mut args, inherited);
    let explicit_window_id =
        own_explicit_window || window.is_some_and(|window| window.explicit_window_id);
    validate(registry, tool, &args, validators).map_err(|e| format!("{tool}: {e}"))?;
    Ok(Step {
        tool,
        args,
        window,
        explicit_window_id,
    })
}

/// The window a step runs in: its own `pid`, its typed `target`, the one it
/// inherits, else the one its live token was read from. The last two are
/// written into the arguments.
fn bind_window(
    registry: &Session<impl Os>,
    args: &mut Value,
    inherited: &mut Option<Window>,
) -> Option<Window> {
    if args.get("pid").is_some() {
        *inherited = Window::named_by(args).or(*inherited);
        return Window::named_by(args);
    }
    // Flat ids beside a typed target are refused, so it inherits none (#8090).
    if args["target"].is_object() {
        let own = Window::named_by(&args["target"]).filter(|_| args["target"]["kind"] == "window");
        *inherited = inherited.or(own);
        return own;
    }
    // With window ids, desktop coordinates target that window instead of the screen.
    if args["scope"] == "desktop"
        && args.get("window_id").is_none()
        && args.get("element_token").is_none()
    {
        return None;
    }
    // A token the runtime no longer holds names nothing (fail closed).
    let token = || {
        let (pid, id) = registry.observations().window_for_token(args)?;
        Some(Window {
            pid: pid.into(),
            window_id: Some(id),
            explicit_window_id: false,
        })
    };
    let exact = inherited.filter(|window| window.window_id.is_some());
    let window = exact.or_else(token).or(*inherited)?;
    *inherited = Some(window);
    let fields = args.as_object_mut().expect("object");
    fields.insert("pid".into(), json!(window.pid));
    if let Some(window_id) = window.window_id {
        fields.entry("window_id").or_insert(json!(window_id));
    }
    Some(window)
}

fn parse_observe(
    registry: &Session<impl Os>,
    fields: Map<String, Value>,
    has_window: bool,
    session: Option<&str>,
) -> Result<Map<String, Value>, String> {
    let mut args = Value::Object(fields);
    prepare_args(registry, OBSERVE_TOOL, &mut args, session)?;
    let fields = args.as_object_mut().expect("object");
    if !has_window && !(fields.contains_key("pid") && fields.contains_key("window_id")) {
        return Err(
            "`pid` and `window_id` are required (no step names a window to inherit from)".into(),
        );
    }
    fields.entry("include_screenshot").or_insert(json!(false));
    fields
        .entry("max_elements")
        .or_insert(json!(DEFAULT_OBSERVE_MAX_ELEMENTS));
    // Diff against the caller's last read of the window unless it asked for
    // a full read (`since:null` or `full_output:true`).
    if fields.get("since") == Some(&Value::Null) {
        fields.remove("since");
    } else if fields.get("full_output") != Some(&json!(true)) {
        fields
            .entry("since")
            .or_insert(json!(crate::window_state_view::SINCE_LATEST));
    }
    // Check the arguments now, with stand-ins for a window known at the end.
    let mut probe = fields.clone();
    probe.entry("pid").or_insert(json!(1));
    probe.entry("window_id").or_insert(json!(1));
    let fields = std::mem::take(fields);
    validate(
        registry,
        OBSERVE_TOOL,
        &Value::Object(probe),
        &mut Validators::new(),
    )?;
    Ok(fields)
}

/// Accept the argument spellings a direct call accepts, reject runtime-private
/// fields and pin the call to the batch's session.
fn prepare_args(
    registry: &Session<impl Os>,
    tool: &str,
    args: &mut Value,
    session: Option<&str>,
) -> Result<(), String> {
    cua_driver_contract::window_id::normalize_window_id_args(args);
    if let Some(def) = registry.get_def(tool) {
        crate::wire::coerce_string_scalars(&def.input_schema, args);
    }
    crate::wire::normalize_argument_aliases(tool, args)?;
    let fields = args.as_object_mut().expect("object");
    if let Some(key) = fields.keys().find(|key| key.starts_with('_')) {
        return Err(format!("`{key}` is reserved and cannot be set"));
    }
    let own = fields.get("session").and_then(Value::as_str).unwrap_or("");
    if !own.is_empty() && own != session.unwrap_or("default") {
        return Err(format!(
            "session `{own}` differs from the batch's session; a batch runs in one session, so \
             set `session` on run_steps itself"
        ));
    }
    if let Some(session) = session {
        fields.insert("session".to_owned(), json!(session));
    }
    Ok(())
}

fn accepts(registry: &Session<impl Os>, tool: &str, field: &str) -> bool {
    registry
        .get_def(tool)
        .is_some_and(|def| def.input_schema["properties"].get(field).is_some())
}

struct Inputs {
    schema: Value,
    validator: jsonschema::Validator,
}

type Validators = BTreeMap<&'static str, Inputs>;

fn validate(
    registry: &Session<impl Os>,
    tool: &'static str,
    args: &Value,
    validators: &mut Validators,
) -> Result<(), String> {
    let def = registry
        .get_def(tool)
        .ok_or_else(|| format!("tool `{tool}` is not available on this platform"))?;
    let inputs = match validators.entry(tool) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => {
            let schema = crate::wire::advertised_runtime_input_schema(&def.name, &def.input_schema);
            let validator = jsonschema::validator_for(&schema)
                .map_err(|error| format!("input schema is unusable: {error}"))?;
            entry.insert(Inputs { schema, validator })
        }
    };
    if let Some(detail) = crate::wire::unknown_argument_in_schema(def, &inputs.schema, args) {
        return Err(format!("unknown {detail}"));
    }
    inputs.validator.validate(args).map_err(|error| {
        let path = error.instance_path().to_string();
        if path.is_empty() {
            format!("invalid arguments: {error}")
        } else {
            format!("invalid arguments at {path}: {error}")
        }
    })
}

/// Whether a refusal names foreground delivery as the route that works:
/// the target ignores background input (Electron, LibreOffice VCL, ...).
/// Only a result that shows nothing was delivered is one, whatever it
/// recommends: sending input that may have landed again could type or click
/// twice.
fn wants_foreground(result: &ToolResult) -> bool {
    if let Some(structured) = &result.structured_content {
        // No `effect` or a refusal effect (macOS says `no_drop`), and no
        // `delivery` record. Every other effect, `suspected_noop` and values
        // this rule does not know included, may have landed.
        let refused = structured
            .get("effect")
            .is_none_or(|effect| matches!(effect.as_str(), Some("refused" | "none" | "no_drop")));
        if !refused || structured.get("delivery").is_some() {
            return false;
        }
        let recommends = |pointer| structured.pointer(pointer).and_then(Value::as_str);
        if recommends("/escalation/recommended")
            .or_else(|| recommends("/refusal/escalation/recommended"))
            == Some("foreground")
        {
            return true;
        }
    }
    let text = first_text(&result.content);
    text.contains("Retry this action with delivery_mode:\"foreground\"")
        || text.contains("Retry with delivery_mode:\"foreground\"")
}

/// Keep the text of a failed batch within `budget` characters: the first
/// part (the step report) up to the budget, then later text parts trimmed
/// to what is left, with a note. Images are kept.
fn fit_error_text(content: &mut Vec<Content>, budget: usize) {
    let mut left = budget;
    let mut trimmed = false;
    for part in content.iter_mut() {
        if let Content::Text { text, .. } = part {
            let length = text.chars().count();
            if length > left {
                *text = text.chars().take(left).collect();
                trimmed = true;
            }
            left = left.saturating_sub(length);
        }
    }
    content.retain(|part| !matches!(part, Content::Text { text, .. } if text.is_empty()));
    if trimmed {
        content.push(Content::text(
            "[the rest of this read was cut so the step report stays readable; call \
             get_window_state for the full window]",
        ));
    }
}

fn first_text(content: &[Content]) -> &str {
    let mut texts = content.iter().filter_map(|part| match part {
        Content::Text { text, .. } => Some(text.trim()),
        _ => None,
    });
    texts.next().unwrap_or("")
}

fn bounded_message(result: &ToolResult) -> String {
    let line = first_text(&result.content).lines().next().unwrap_or("");
    let mut message: String = line.chars().take(MESSAGE_LIMIT).collect();
    if line.chars().count() > MESSAGE_LIMIT {
        message.push_str("...");
    }
    message
}

#[cfg(test)]
mod tests;

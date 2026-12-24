// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Shared tool-parameter schema fragments + a cross-platform consistency gate.
//!
//! Every platform crate hand-writes its tool `input_schema` as an inline
//! `json!` block. Before this module those blocks drifted: the same logical
//! param (`session`, `delivery_mode`, `modifier`, …) was defined slightly
//! differently per platform, and `additionalProperties:false` turned that drift
//! into hard client breakage (a client that sends `session` to a Windows tool
//! that never declared it gets *rejected*, not ignored).
//!
//! Two halves:
//!  1. **Fragments** — canonical `serde_json::Value` builders for each shared
//!     param. Platforms compose their schemas from these instead of re-typing.
//!  2. **The gate** — [`shared_schema_violations`] compares a tool's declared
//!     params against the canon (structurally, ignoring prose) plus a per-tool
//!     required-set spec. Each platform calls it from a test against its own
//!     registry, so CI fails the moment a platform drifts.
//!
//! Descriptions are generally not compared because prose can legitimately vary
//! per tool (a `delivery_mode` blurb mentioning "PIXEL click" vs "AX insert").
//! The `session` guidance is the exception: action tools must tell callers that
//! public labels are preferred for multi-call work and must be repeated on each
//! call. Lifecycle-management tools keep their resource-specific wording.

use serde_json::{json, Value};

// ── Fragments ────────────────────────────────────────────────────────────────

/// `session` is an optional public lifecycle label. Uniform across every tool.
pub fn session_schema() -> Value {
    json!({
        "type": "string",
        "description": cua_driver_contract::MULTI_CALL_SESSION_DESCRIPTION
    })
}

/// Canonical lifecycle guidance plus a tool-specific ownership or precedence note.
pub fn session_schema_with(note: &str) -> Value {
    let mut schema = session_schema();
    schema["description"] = Value::String(format!(
        "{} {note}",
        cua_driver_contract::MULTI_CALL_SESSION_DESCRIPTION
    ));
    schema
}

/// `delivery_mode` — the best-effort-background ladder rung. The prose varies by
/// tool (the surface it injects through differs), so callers may pass their own
/// `description`; the shape is fixed here.
pub fn delivery_mode_schema_with(description: &str) -> Value {
    json!({ "type": "string", "enum": ["background", "foreground"], "description": description })
}

/// `delivery_mode` with the generic, tool-agnostic blurb.
pub fn delivery_mode_schema() -> Value {
    delivery_mode_schema_with(
        "Default \"background\": no fronting or focus steal. \"foreground\": briefly \
         front the target, act, then restore the prior app; the last resort when \
         background did not land.",
    )
}

/// `modifier` — held modifier keys for a pointer action.
pub fn modifier_schema() -> Value {
    json!({
        "type": "array",
        "items": { "type": "string" },
        "description": "Modifier keys held during the action: cmd, shift, option/alt, ctrl."
    })
}

/// `button` — which mouse button.
pub fn button_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["left", "right", "middle"],
        "description": "Mouse button. Default \"left\"."
    })
}

/// A buttonless click moves the cursor without pressing or releasing.
pub fn click_button_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["left", "right", "middle", "none"],
        "description": "Default left. Use right for a context menu or none to hover at x/y without pressing. A window target uses screenshot pixels. With no target only the agent cursor moves. Explicit desktop scope moves the real pointer."
    })
}

/// `scope` — window-local vs desktop-absolute coordinate frame for windowless
/// pointer actions.
pub fn scope_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["window", "desktop"],
        "description": "Coordinate frame (default \"window\"). Pass \"desktop\" \
            with x,y and NO pid/window_id for a windowless screen-absolute action \
            (coordinates read from get_desktop_state). Per-call; not a setting."
    })
}

/// `element_token` — the opaque, validity-checked handle from get_window_state.
pub fn element_token_schema() -> Value {
    json!({
        "type": "string",
        "pattern": "^s[0-9a-f]{8}:[0-9]+$",
        "description": "Element handle `<snapshot_id>:<row>` from get_window_state: \
            row `[11]` of snapshot s0000002a is \"s0000002a:11\"."
    })
}

/// Default and bounds for the per-call accessibility-walk budget
/// (`timeout_ms`), the same on every platform.
pub const TIMEOUT_MS_DEFAULT: u64 = 1000;
pub const TIMEOUT_MS_MIN: u64 = 100;
pub const TIMEOUT_MS_MAX: u64 = 120_000;

/// Shared `timeout_ms` parameter: wall-clock budget for the accessibility walk
/// behind an observation tool, with the same default, bounds, and partial-tree
/// semantics on every platform (see [`crate::walk_budget`]).
pub fn timeout_ms_schema() -> Value {
    window_timeout_schema(TIMEOUT_MS_DEFAULT)
}

fn window_timeout_schema(default: u64) -> Value {
    json!({
        "type": "integer",
        "minimum": TIMEOUT_MS_MIN,
        "maximum": TIMEOUT_MS_MAX,
        "default": default,
        "description": format!(
            "Tree walk budget in ms (default {default}, configurable via get_window_state.timeout_ms). \
             Linux allows 2000 ms on the first read (4000 ms for Chromium/Electron) if unset. On timeout the tree is partial \
             (truncated:true, elements_complete:false). Raise the budget or narrow the read."
        )
    })
}

/// Refresh the parameter description and default on a copy of a cached
/// get_window_state schema. Tool definitions outlive live set_config writes.
pub fn refresh_window_timeout(schema: &mut Value) {
    if let Some(timeout) = schema.pointer_mut("/properties/timeout_ms") {
        let default = crate::walk_defaults::active().resolve_timeout(None, None);
        *timeout = window_timeout_schema(default);
    }
}

pub fn desktop_metadata_schema() -> Value {
    json!({
        "type":"string", "enum":["display","pointer"],
        "description":"Read only display dimensions and scale, or OS pointer position. No screenshot is taken. Omit screenshot options."
    })
}

/// Shared `get_desktop_state.max_image_dimension`: a long-edge cap whose
/// downsizing is mapped back for later desktop-scope actions
/// (`crate::desktop_capture_scale`) and by the capture's `capture_id`.
pub fn desktop_max_image_dimension_schema() -> Value {
    json!({
        "type": "integer",
        "minimum": 0,
        "description": "Optional long-edge cap for the returned PNG, in pixels (aspect ratio \
            preserved). Pass 0 for full-size native capture. When omitted, macOS uses the \
            configured default (1366 unless changed via config), while Linux and Windows \
            return the full-size capture. When the cap downsizes the image, the response \
            reports `screenshot_original_width/height`, and x/y read off it for this \
            session's later scope:\"desktop\" actions (or passed with its `capture_id`) \
            are mapped back to the full-size frame automatically."
    })
}

/// Clamp a caller-supplied `timeout_ms` to the shared bounds, or apply the
/// default when absent / not an integer.
pub fn resolve_timeout_ms(value: Option<&Value>) -> u64 {
    value
        .and_then(Value::as_u64)
        .map(|v| v.clamp(TIMEOUT_MS_MIN, TIMEOUT_MS_MAX))
        .unwrap_or(TIMEOUT_MS_DEFAULT)
}

/// Default and bounds for the per-call macOS window-capture deadline
/// (`capture_timeout_ms`) on `get_window_state`.
pub const CAPTURE_TIMEOUT_MS_DEFAULT: u64 = 5_000;
pub const CAPTURE_TIMEOUT_MS_MIN: u64 = 500;
pub const CAPTURE_TIMEOUT_MS_MAX: u64 = 30_000;

/// Schema for `get_window_state.capture_timeout_ms` on macOS: one monotonic
/// wall-clock deadline covering the entire screenshot attempt across all
/// capture backends.
pub fn capture_timeout_ms_schema() -> Value {
    json!({
        "type": "integer",
        "minimum": CAPTURE_TIMEOUT_MS_MIN,
        "maximum": CAPTURE_TIMEOUT_MS_MAX,
        "default": CAPTURE_TIMEOUT_MS_DEFAULT,
        "description": format!(
            "Unified screenshot capture deadline in ms covering every capture backend \
             (default {CAPTURE_TIMEOUT_MS_DEFAULT}, allowed {CAPTURE_TIMEOUT_MS_MIN}-{CAPTURE_TIMEOUT_MS_MAX}). \
             On expiry the accessibility tree is returned without an image \
             (screenshot_error.code \"px_capture_unavailable\", capture_timed_out: true)."
        )
    })
}

/// Parse a caller-supplied `capture_timeout_ms`, returning the default when
/// absent or null and rejecting non-integers or values outside the allowed
/// range.
pub fn parse_capture_timeout_ms(value: Option<&Value>) -> Result<u64, String> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(CAPTURE_TIMEOUT_MS_DEFAULT);
    };
    let invalid = || {
        format!(
            "get_window_state.capture_timeout_ms must be an integer from \
             {CAPTURE_TIMEOUT_MS_MIN} through {CAPTURE_TIMEOUT_MS_MAX}."
        )
    };
    let ms = value.as_u64().ok_or_else(invalid)?;
    if !(CAPTURE_TIMEOUT_MS_MIN..=CAPTURE_TIMEOUT_MS_MAX).contains(&ms) {
        return Err(invalid());
    }
    Ok(ms)
}

// ── The gate ─────────────────────────────────────────────────────────────────

/// The canonical *shape* of each shared param (description stripped). `None` for
/// any param name that is not part of the shared, cross-platform contract —
/// genuinely platform-specific params (`bundle_id`, `aumid`, …) are simply not
/// listed and the gate ignores them.
fn shared_param_canonical(tool: &str, name: &str) -> Option<Value> {
    let v = match name {
        "session" => session_schema(),
        "delivery_mode" => delivery_mode_schema(),
        "modifier" => modifier_schema(),
        "button" if tool == "click" => click_button_schema(),
        "button" => button_schema(),
        "scope" => scope_schema(),
        "element_token" => element_token_schema(),
        "timeout_ms" => timeout_ms_schema(),
        _ => return None,
    };
    Some(structural(&v))
}

/// The canonical `required` array for tools whose required-set drifted across
/// platforms. `None` = not pinned (the gate ignores that tool's required list).
/// Conditionally-required params (e.g. `pid`, required at runtime unless
/// `scope:"desktop"`) are intentionally NOT in `required` — the schema can't
/// express the condition, so it's validated in code with a clear error.
fn required_canonical(tool: &str) -> Option<&'static [&'static str]> {
    Some(match tool {
        // `pid` is conditionally required (validated in code: needed unless a
        // windowless desktop-scope call), so it is intentionally NOT pinned here.
        "click" => &[],
        "set_value" => &["value"],
        "scroll" => &["direction"],
        _ => return None,
    })
}

/// Reduce a param schema to the parts that govern client compatibility —
/// `type`, `enum`, `pattern`, and (recursively) `items` — dropping
/// `description` and other prose so per-tool wording differences don't trip the gate.
fn structural(schema: &Value) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(t) = schema.get("type") {
        out.insert("type".into(), t.clone());
    }
    if let Some(e) = schema.get("enum") {
        out.insert("enum".into(), e.clone());
    }
    if let Some(pattern) = schema.get("pattern") {
        out.insert("pattern".into(), pattern.clone());
    }
    if let Some(items) = schema.get("items") {
        out.insert("items".into(), structural(items));
    }
    Value::Object(out)
}

fn session_guidance_is_exempt(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "start_session"
            | "end_session"
            | "get_session"
            | "list_sessions"
            | "set_agent_cursor"
            | "get_agent_cursor_state"
    )
}

fn session_description_has_multi_call_guidance(schema: &Value) -> bool {
    schema
        .get("description")
        .and_then(Value::as_str)
        .map(|description| description.split_whitespace().collect::<Vec<_>>().join(" "))
        .is_some_and(|description| {
            description.contains("prefer a short public session label")
                && description.contains("repeat it on every call that accepts it")
        })
}

/// Check one tool's `input_schema` against the shared canon. Returns a list of
/// human-readable violation strings (empty == consistent). Each platform calls
/// this for every tool in its registry from a test.
pub fn shared_schema_violations(tool_name: &str, input_schema: &Value) -> Vec<String> {
    let mut violations = Vec::new();

    // 1. Every declared param that IS a shared param must match the canon shape.
    if let Some(props) = input_schema.get("properties").and_then(|p| p.as_object()) {
        for (pname, pschema) in props {
            if let Some(canon) = shared_param_canonical(tool_name, pname) {
                let got = structural(pschema);
                if got != canon {
                    violations.push(format!(
                        "{tool_name}.{pname}: shape {got} diverges from shared canon {canon}"
                    ));
                }
            }
            if pname == "session"
                && !session_guidance_is_exempt(tool_name)
                && !session_description_has_multi_call_guidance(pschema)
            {
                violations.push(format!(
                    "{tool_name}.session: description must prefer a short public session label \
                     for multi-call work and tell callers to repeat it on every accepting call"
                ));
            }
        }
    }

    // 2. Pinned tools must declare exactly the canonical required-set.
    if let Some(want) = required_canonical(tool_name) {
        let got: Vec<String> = input_schema
            .get("required")
            .and_then(|r| r.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let mut got_sorted = got.clone();
        got_sorted.sort();
        let mut want_sorted: Vec<String> = want.iter().map(|s| (*s).to_owned()).collect();
        want_sorted.sort();
        if got_sorted != want_sorted {
            violations.push(format!(
                "{tool_name}.required: {got_sorted:?} diverges from canon {want_sorted:?}"
            ));
        }
    }

    violations
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_ms_resolves_default_and_clamps() {
        assert_eq!(resolve_timeout_ms(None), TIMEOUT_MS_DEFAULT);
        assert_eq!(resolve_timeout_ms(Some(&json!("fast"))), TIMEOUT_MS_DEFAULT);
        assert_eq!(resolve_timeout_ms(Some(&json!(5))), TIMEOUT_MS_MIN);
        assert_eq!(resolve_timeout_ms(Some(&json!(5_000))), 5_000);
        assert_eq!(resolve_timeout_ms(Some(&json!(10_000_000))), TIMEOUT_MS_MAX);
        let schema = timeout_ms_schema();
        assert_eq!(schema["default"], TIMEOUT_MS_DEFAULT);
        assert!(schema["description"].as_str().is_some_and(
            |d| d.contains("2000 ms on the first read (4000 ms for Chromium/Electron)")
        ));
        assert!(shared_schema_violations(
            "get_window_state",
            &json!({"type":"object","properties":{"timeout_ms": schema}})
        )
        .is_empty());
    }

    #[test]
    fn structural_strips_description_keeps_type_and_enum() {
        let with_prose = json!({ "type": "string", "enum": ["a", "b"], "description": "x" });
        let s = structural(&with_prose);
        assert_eq!(s, json!({ "type": "string", "enum": ["a", "b"] }));
    }

    #[test]
    fn action_session_description_without_repeat_guidance_is_flagged() {
        let tool = json!({
            "type": "object",
            "properties": {
                "session": { "type": "string", "description": "Optional session id." }
            }
        });
        let violations = shared_schema_violations("clipboard_write", &tool);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].contains("repeat it on every accepting call"));
    }

    #[test]
    fn lifecycle_session_tools_keep_resource_specific_descriptions() {
        let tool = json!({
            "type": "object",
            "properties": {
                "session": { "type": "string", "description": "Public label to end." }
            }
        });
        assert!(shared_schema_violations("end_session", &tool).is_empty());
    }

    #[test]
    fn matching_param_with_different_prose_passes() {
        // Same shape, different description → no violation.
        let tool = json!({
            "type": "object",
            "properties": {
                "delivery_mode": delivery_mode_schema_with("a totally different blurb")
            }
        });
        assert!(shared_schema_violations("click", &tool).is_empty());
    }

    #[test]
    fn wrong_enum_is_flagged() {
        let tool = json!({
            "type": "object",
            "properties": {
                "button": { "type": "string", "enum": ["left", "right"] }
            }
        });
        let v = shared_schema_violations("click", &tool);
        assert_eq!(v.len(), 1, "stale button enum must be flagged: {v:?}");
    }

    #[test]
    fn non_shared_param_is_ignored() {
        let tool = json!({ "type": "object", "properties": { "bundle_id": { "type": "string" } } });
        assert!(shared_schema_violations("launch_app", &tool).is_empty());
    }

    #[test]
    fn required_set_drift_is_flagged() {
        // click pinned to [] — a stray required `pid` must trip the gate.
        let tool = json!({ "type": "object", "required": ["pid"], "properties": {} });
        let v = shared_schema_violations("click", &tool);
        assert!(v.iter().any(|s| s.contains("required")), "got {v:?}");
    }

    #[test]
    fn canonical_click_required_passes() {
        let tool = json!({ "type": "object", "required": [], "properties": {} });
        assert!(shared_schema_violations("click", &tool).is_empty());
    }

    #[test]
    fn element_token_tools_must_not_require_pid() {
        let invalid = json!({ "type": "object", "required": ["pid", "value"], "properties": {} });
        let violations = shared_schema_violations("set_value", &invalid);
        assert!(
            violations.iter().any(|s| s.contains("required")),
            "{violations:?}"
        );
        let set_value = json!({ "type": "object", "required": ["value"], "properties": {} });
        assert!(shared_schema_violations("set_value", &set_value).is_empty());
    }
    #[test]
    fn element_token_pattern_matches_the_minted_wire_shape() {
        let schema = element_token_schema();
        let validator = jsonschema::validator_for(&schema).expect("element token schema compiles");
        for (snapshot_id, element_index) in
            [(0_u32, 0_usize), (1_u32, 42_usize), (u32::MAX, usize::MAX)]
        {
            let token = crate::element_token::token_for(snapshot_id, element_index);
            assert!(
                validator.is_valid(&json!(token)),
                "advertised element_token schema rejected minted token {token}"
            );
        }
    }

    #[test]
    fn missing_shared_element_token_pattern_is_flagged() {
        let tool = json!({
            "type": "object",
            "properties": {
                "element_token": { "type": "string" }
            }
        });
        let violations = shared_schema_violations("click", &tool);
        assert!(
            violations.iter().any(|item| item.contains("element_token")),
            "missing element_token pattern must be flagged: {violations:?}"
        );
    }

    #[test]
    fn element_token_pattern_drift_is_flagged() {
        let tool = json!({
            "type": "object",
            "properties": {
                "element_token": { "type": "string", "pattern": "^wrong$" }
            }
        });
        let violations = shared_schema_violations("click", &tool);
        assert!(
            violations.iter().any(|item| item.contains("element_token")),
            "element_token pattern drift must be flagged: {violations:?}"
        );
    }

    #[test]
    fn parse_capture_timeout_ms_enforces_default_and_bounds() {
        assert_eq!(
            parse_capture_timeout_ms(None).unwrap(),
            CAPTURE_TIMEOUT_MS_DEFAULT
        );
        assert_eq!(
            parse_capture_timeout_ms(Some(&Value::Null)).unwrap(),
            CAPTURE_TIMEOUT_MS_DEFAULT
        );
        assert_eq!(
            parse_capture_timeout_ms(Some(&json!(CAPTURE_TIMEOUT_MS_MIN))).unwrap(),
            CAPTURE_TIMEOUT_MS_MIN
        );
        assert_eq!(
            parse_capture_timeout_ms(Some(&json!(CAPTURE_TIMEOUT_MS_MAX))).unwrap(),
            CAPTURE_TIMEOUT_MS_MAX
        );
        assert_eq!(parse_capture_timeout_ms(Some(&json!(2500))).unwrap(), 2500);
        for bad in [
            json!(0),
            json!(499),
            json!(30_001),
            json!(-100),
            json!(1500.5),
            json!("5000"),
            json!(true),
        ] {
            let err = parse_capture_timeout_ms(Some(&bad)).unwrap_err();
            assert!(err.contains("capture_timeout_ms"), "{bad}: {err}");
        }
    }
}

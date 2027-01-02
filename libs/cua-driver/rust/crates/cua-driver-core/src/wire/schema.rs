// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

pub use cua_driver_contract::{CAPABILITY_VERSION, TOOLS_LIST_SCHEMA_VERSION};
use serde_json::{json, Value};

/// Metadata for a single tool.
#[derive(Debug, Clone)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub read_only: bool,
    pub destructive: bool,
    pub idempotent: bool,
    pub open_world: bool,
}

impl ToolDef {
    /// Build the runtime MCP definition from a canonical client contract.
    /// Only migrated tools use this bridge; platform-specific tools continue
    /// to own their live schemas until they can pass parity checks.
    pub fn from_contract(contract: &cua_driver_contract::ToolContract) -> Self {
        assert_eq!(
            contract.schema_mode,
            cua_driver_contract::SchemaMode::CanonicalRuntime,
            "portable subset contracts cannot replace live runtime schemas"
        );
        Self {
            name: contract.name.clone(),
            description: contract.description.clone(),
            input_schema: contract.input_schema.clone(),
            read_only: contract.annotations.read_only,
            destructive: contract.annotations.destructive,
            idempotent: contract.annotations.idempotent,
            open_world: contract.annotations.open_world,
        }
    }

    pub fn to_list_entry(&self) -> Value {
        // `capabilities` is always emitted (even when empty) so consumers
        // can rely on the key existing. Additive only — old consumers
        // that ignore the field keep working unchanged.
        //
        // Published SDK tools resolve capabilities from their typed Rust
        // contract. The legacy map remains only for runtime-only tools.
        let input_schema = advertised_runtime_input_schema(&self.name, &self.input_schema);
        let caps = advertised_capabilities_for(&self.name, &input_schema);
        let risk = super::risk_metadata_json(&self.name);
        let mut entry = serde_json::json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": input_schema,
            "annotations": {
                "readOnlyHint": self.read_only,
                "destructiveHint": self.destructive,
                "idempotentHint": self.idempotent,
                "openWorldHint": self.open_world,
            },
            "capabilities": caps,
            "risk": risk,
        });
        // Advertise the refusal envelope alongside the success shape. MCP
        // holds every `structuredContent` we emit — refusals included — to
        // the advertised schema, and a success-only schema made strict
        // clients discard our refusal message in favour of a schema error.
        // The `tools/call` boundary answers from the same lookup, so what a
        // client is promised and what it is held to cannot drift.
        if let Some(output_schema) = cua_driver_contract::advertised_tool_output_schema(&self.name)
        {
            entry
                .as_object_mut()
                .expect("tool list entry is an object")
                .insert("outputSchema".into(), output_schema);
        }
        entry
    }
}

pub(crate) fn region_schema(description: &str) -> Value {
    let start = json!({"type":"number","minimum":0});
    // Vertex accepts only inclusive bounds. Region::check rejects zero
    // while allowing fractional pixels and CSS coordinates.
    let side = json!({"type":"number","minimum":0,"description":"Must be greater than zero."});
    json!({"type":"object","description":description,"additionalProperties":false,
        "required":["x","y","width","height"],"properties":{"x":start,"y":start,"width":side,"height":side}})
}

fn accepts_runtime_argument(tool_name: &str, key: &str) -> bool {
    match key {
        "session" => true,
        key if key == crate::post_action_wait::POST_ACTION_WAIT_ARG => {
            crate::post_action_wait::accepts(tool_name)
        }
        key if key == crate::post_action_verify::SCREENSHOT_AFTER_ARG
            || key == crate::post_action_verify::INCLUDE_TREE_ARG =>
        {
            crate::post_action_verify::accepts(tool_name)
        }
        key if key == crate::ui_tree_revision::UI_TREE_REVISION_ARG => {
            crate::ui_tree_revision::accepts(tool_name)
        }
        "capture_filter" | "region" => {
            matches!(tool_name, "get_window_state" | "get_desktop_state")
        }
        key if key == "capture_id" || key == crate::coordinate_space::COORDINATE_SPACE_ARG => {
            matches!(tool_name, "get_window_state" | "get_desktop_state")
                || crate::coordinate_space::accepts(tool_name)
        }
        _ => false,
    }
}

/// The argument names absent from the tool's advertised closed schema, as one
/// refusal message that also lists the accepted names, so the caller can fix
/// every name in one retry instead of guessing one at a time.
pub(crate) fn unknown_argument(def: &ToolDef, args: &Value) -> Option<String> {
    if def.input_schema["additionalProperties"] != false {
        return None;
    }
    let supplied = args.as_object()?;
    if let Some(properties) = def
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
    {
        if supplied
            .keys()
            .all(|name| properties.contains_key(name) || accepts_runtime_argument(&def.name, name))
        {
            return None;
        }
    }
    let schema = advertised_runtime_input_schema(&def.name, &def.input_schema);
    let properties = schema.get("properties").and_then(Value::as_object);
    let unknown: Vec<&str> = supplied
        .keys()
        .filter(|name| !properties.is_some_and(|properties| properties.contains_key(*name)))
        .map(String::as_str)
        .collect();
    if unknown.is_empty() {
        return None;
    }
    // Actions take tokens or pixels, so a target given by name needs a read.
    const NAME_TARGET: &[&str] = &["role", "name", "label", "app", "window", "nth"];
    let name_targeted = crate::batch_tools::BATCHABLE_TOOLS.contains(&def.name.as_str())
        && unknown.iter().all(|name| NAME_TARGET.contains(name));
    let accepted: Vec<&str> = properties
        .map(|properties| {
            properties
                .keys()
                .map(String::as_str)
                .filter(|name| *name != "session")
                .collect()
        })
        .unwrap_or_default();
    let noun = if unknown.len() == 1 {
        "argument"
    } else {
        "arguments"
    };
    let hint = if name_targeted {
        ". Actions do not look targets up: find the window with list_windows, read it with \
         get_window_state (`query` narrows by name) and pass the row's element_token"
    } else {
        ""
    };
    Some(format!(
        "{noun} {}; accepted: {}{hint}",
        unknown.join(", "),
        accepted.join(", ")
    ))
}

/// Rewrite argument spellings models guess into the advertised ones, before
/// the closed schema is checked. Shared by dispatch and `run_steps` step
/// validation, so a batch step accepts what a direct call accepts. `Err` is a
/// refusal detail for an alias that cannot be translated.
pub(crate) fn normalize_argument_aliases(tool_name: &str, args: &mut Value) -> Result<(), String> {
    if cfg!(target_os = "linux") && tool_name == "set_value" {
        if let Some(value @ Value::Number(_)) = args.get_mut("value") {
            *value = Value::String(value.to_string());
        }
    }
    normalize_key_args(tool_name, args);
    normalize_menu_args(tool_name, args);
    normalize_scroll_args(tool_name, args)?;
    validate_window_state_args(tool_name, args)?;
    normalize_set_config_args(tool_name, args)
}

/// Validate the per-call override before dispatch so all backends accept the
/// same range, including zero for native resolution.
fn validate_window_state_args(tool_name: &str, args: &Value) -> Result<(), String> {
    if tool_name == "get_window_state" {
        if let Some(value) = args.get("max_image_dimension") {
            if value.as_u64().and_then(|n| u32::try_from(n).ok()).is_none() {
                return Err(
                    "max_image_dimension must be an integer between 0 and 4294967295".into(),
                );
            }
        }
    }
    Ok(())
}

/// `{key, value}` is unadvertised; rewrite it before the closed schema rejects `key`.
fn normalize_set_config_args(tool_name: &str, args: &mut Value) -> Result<(), String> {
    let Some(object) = args.as_object_mut().filter(|_| tool_name == "set_config") else {
        return Ok(());
    };
    match (object.remove("key"), object.remove("value")) {
        (None, None) => Ok(()),
        (Some(Value::String(key)), Some(value))
            if !key.starts_with('_') && !matches!(key.as_str(), "key" | "value" | "session") =>
        {
            object.insert(key, value);
            Ok(())
        }
        (Some(Value::String(key)), Some(_)) => Err(format!("key '{key}' is reserved")),
        (Some(_), _) => Err("key requires an exact value".into()),
        (None, Some(_)) => Err("value requires an exact key".into()),
    }
}

/// `invoke_menu` takes `path` as a list of labels. Models also send
/// `menu_path`, a JSON-encoded list, or one "File > Save As..." string.
fn normalize_menu_args(tool_name: &str, args: &mut Value) {
    if tool_name != "invoke_menu" {
        return;
    }
    let Some(arguments) = args.as_object_mut() else {
        return;
    };
    if !arguments.contains_key("path") {
        if let Some(alias) = ["menu_path", "menu", "items"]
            .iter()
            .find(|alias| arguments.contains_key(**alias))
        {
            let value = arguments.remove(*alias).expect("present");
            arguments.insert("path".to_owned(), value);
        }
    }
    let Some(Value::String(text)) = arguments.get("path") else {
        return;
    };
    let text = text.trim();
    let labels: Vec<String> = match serde_json::from_str::<Vec<String>>(text) {
        Ok(labels) => labels,
        Err(_) => text
            .split(['>', '→'])
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .map(str::to_owned)
            .collect(),
    };
    if !labels.is_empty() {
        arguments.insert(
            "path".to_owned(),
            Value::Array(labels.into_iter().map(Value::String).collect()),
        );
    }
}

/// The JSON types a property schema admits, from `type` (a string or a list)
/// and the `type` of each `anyOf`/`oneOf` branch. Empty when the schema
/// declares none.
fn declared_types(schema: &Value) -> Vec<&str> {
    fn add<'v>(types: &mut Vec<&'v str>, value: Option<&'v Value>) {
        match value {
            Some(Value::String(name)) => types.push(name.as_str()),
            Some(Value::Array(names)) => types.extend(names.iter().filter_map(Value::as_str)),
            _ => {}
        }
    }
    let mut types = Vec::new();
    add(&mut types, schema.get("type"));
    for key in ["anyOf", "oneOf"] {
        if let Some(branches) = schema.get(key).and_then(Value::as_array) {
            for branch in branches {
                add(&mut types, branch.get("type"));
            }
        }
    }
    types
}

/// Models sometimes send scalars as strings (`"include_screenshot": "false"`,
/// `"observe": "true"`, `"pid": "4211"`). A tool reading `as_bool()` would
/// silently take `"false"` as absent and use the default, which is the
/// opposite of what was asked. Rewrite a top-level string argument into the
/// boolean, integer or number its schema declares, but only when the schema
/// does not also admit a string, so no string-valued field is reinterpreted.
pub(crate) fn coerce_string_scalars(schema: &Value, args: &mut Value) {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return;
    };
    let Some(arguments) = args.as_object_mut() else {
        return;
    };
    for (name, value) in arguments.iter_mut() {
        let Value::String(text) = value else {
            continue;
        };
        let Some(property) = properties.get(name) else {
            continue;
        };
        let types = declared_types(property);
        if types.is_empty() || types.contains(&"string") {
            continue;
        }
        let text = text.trim();
        let coerced = if types.contains(&"boolean") && text.eq_ignore_ascii_case("true") {
            Some(Value::Bool(true))
        } else if types.contains(&"boolean") && text.eq_ignore_ascii_case("false") {
            Some(Value::Bool(false))
        } else if types.contains(&"integer") {
            text.parse::<i64>()
                .map(Value::from)
                .or_else(|_| text.parse::<u64>().map(Value::from))
                .ok()
        } else if types.contains(&"number") {
            text.parse::<f64>()
                .ok()
                .filter(|number| number.is_finite())
                .and_then(|number| serde_json::Number::from_f64(number).map(Value::Number))
        } else {
            None
        };
        if let Some(coerced) = coerced {
            *value = coerced;
        }
    }
}

/// Key spellings models reach for that every platform's key table spells
/// differently. Only unambiguous renames: `delete` itself means backspace on
/// macOS and forward delete elsewhere, so it is left alone.
fn canonical_key_name(key: &str) -> Option<&'static str> {
    let folded: String = key
        .chars()
        .filter(|c| !matches!(c, '_' | '-' | ' '))
        .flat_map(char::to_lowercase)
        .collect();
    Some(match folded.as_str() {
        "pagedown" | "pgdn" | "pgdown" | "pagedn" => "pagedown",
        "pageup" | "pgup" => "pageup",
        "arrowleft" | "leftarrow" => "left",
        "arrowright" | "rightarrow" => "right",
        "arrowup" | "uparrow" => "up",
        "arrowdown" | "downarrow" => "down",
        "forwarddelete" | "fwddelete" | "deleteforward" => {
            if cfg!(target_os = "macos") {
                "forward_delete"
            } else {
                "delete"
            }
        }
        _ => return None,
    })
}

/// Split combinations such as "shift+Right" and canonicalize key names.
fn normalize_key_args(tool_name: &str, args: &mut Value) {
    let Some(arguments) = args.as_object_mut() else {
        return;
    };
    if tool_name == "press_key" {
        let Some(key) = arguments
            .get("key")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return;
        };
        let mut key = key.trim().to_owned();
        if key.chars().count() > 1 && key.contains('+') && !key.ends_with('+') {
            let parts: Vec<String> = key.split('+').map(|part| part.trim().to_owned()).collect();
            if parts.iter().all(|part| !part.is_empty()) {
                let (modifiers, last) = parts.split_at(parts.len() - 1);
                let mut merged = match arguments.get("modifiers") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(Value::Array(existing)) => existing.clone(),
                    // Left in place for the decoder to refuse.
                    Some(_) => return,
                };
                for modifier in modifiers {
                    let modifier = Value::String(modifier.to_lowercase());
                    if !merged.contains(&modifier) {
                        merged.push(modifier);
                    }
                }
                arguments.insert("modifiers".to_owned(), Value::Array(merged));
                key = last[0].clone();
            }
        }
        if let Some(canonical) = canonical_key_name(&key) {
            key = canonical.to_owned();
        }
        arguments.insert("key".to_owned(), Value::String(key));
    }
}

/// A larger `dx`/`dy` magnitude than this many notches is read as pixels.
const SCROLL_MAX_NOTCHES: f64 = 50.0;
/// Pixels per wheel notch when `dx`/`dy` is given in pixels (a Chromium
/// wheel notch scrolls about 100 px).
const SCROLL_PIXELS_PER_NOTCH: f64 = 100.0;

/// `scroll` takes `direction` plus `amount` (wheel notches) on every platform.
/// Models reach for signed `dx`/`dy` deltas (sometimes as strings), so
/// translate them: positive `dy` scrolls down and positive `dx` right, as in
/// DOM `scrollBy` and wheel `deltaY`. A magnitude up to 50 counts notches; a
/// larger one is pixels at 100 px per notch, clamped to 50 notches. An
/// explicit `direction` (and `amount`) wins over `dx`/`dy`.
fn normalize_scroll_args(tool_name: &str, args: &mut Value) -> Result<(), String> {
    if tool_name != "scroll" {
        return Ok(());
    }
    let Some(arguments) = args.as_object_mut() else {
        return Ok(());
    };
    let read = |value: Option<Value>| -> Result<f64, String> {
        match value {
            None | Some(Value::Null) => Ok(0.0),
            Some(value) => value
                .as_f64()
                .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
                .filter(|number: &f64| number.is_finite())
                .ok_or_else(|| format!("dx/dy must be numbers, got {value}")),
        }
    };
    if !arguments.contains_key("dx") && !arguments.contains_key("dy") {
        return Ok(());
    }
    let dx = read(arguments.remove("dx"))?;
    let dy = read(arguments.remove("dy"))?;
    if arguments.contains_key("direction") {
        return Ok(());
    }
    let (direction, delta) = match (dx != 0.0, dy != 0.0) {
        (true, true) => {
            return Err(format!(
                "scroll moves along one axis per call, got dx={dx} and dy={dy}. Pass only dx or \
                 dy (or direction and amount), or use two scroll steps in run_steps."
            ))
        }
        (false, false) => {
            return Err(
                "dx and dy are both 0, so there is nothing to scroll. Pass direction \
                 (up, down, left or right) and amount (wheel notches). To hover without \
                 scrolling, use hover."
                    .to_owned(),
            )
        }
        (false, true) => (if dy > 0.0 { "down" } else { "up" }, dy),
        (true, false) => (if dx > 0.0 { "right" } else { "left" }, dx),
    };
    let magnitude = delta.abs();
    let notches = if magnitude <= SCROLL_MAX_NOTCHES {
        magnitude
    } else {
        magnitude / SCROLL_PIXELS_PER_NOTCH
    };
    let notches = notches.round().clamp(1.0, SCROLL_MAX_NOTCHES) as u64;
    arguments.insert("direction".to_owned(), Value::String(direction.to_owned()));
    arguments
        .entry("amount")
        .or_insert_with(|| serde_json::json!(notches));
    Ok(())
}

pub(crate) fn advertised_runtime_input_schema(tool_name: &str, schema: &Value) -> Value {
    let mut schema = schema.clone();
    if tool_name == "get_window_state" {
        crate::tool_schema::refresh_window_timeout(&mut schema);
    }
    let closed = schema["additionalProperties"] == false;
    let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) else {
        return schema;
    };
    // Dispatch reads `session` for every tool, so every closed schema must admit it.
    if closed {
        properties
            .entry("session")
            .or_insert_with(crate::tool_schema::session_schema);
    }
    // Dispatch reads `post_action_wait` for every action that waits for the
    // post-action window-change report (see `crate::post_action_wait`).
    if crate::post_action_wait::accepts(tool_name) {
        properties
            .entry(crate::post_action_wait::POST_ACTION_WAIT_ARG)
            .or_insert_with(crate::post_action_wait::schema);
    }
    if crate::post_action_verify::accepts(tool_name) {
        properties
            .entry(crate::post_action_verify::SCREENSHOT_AFTER_ARG)
            .or_insert_with(crate::post_action_verify::screenshot_after_schema);
        properties
            .entry(crate::post_action_verify::INCLUDE_TREE_ARG)
            .or_insert_with(crate::post_action_verify::include_tree_schema);
    }
    // Dispatch checks `ui_tree_revision` before delivery (see
    // `crate::ui_tree_revision`).
    if crate::ui_tree_revision::accepts(tool_name) {
        properties
            .entry(crate::ui_tree_revision::UI_TREE_REVISION_ARG)
            .or_insert_with(crate::ui_tree_revision::schema);
    }
    // Dispatch maps host-rescaled coordinates back into the driver's returned
    // screenshot space before delivery (see `crate::coordinate_space`).
    let observation = matches!(tool_name, "get_window_state" | "get_desktop_state");
    if observation {
        properties.insert(
            "capture_filter".into(),
            cua_driver_contract::capture_filter_schema(),
        );
        let description = "Crop at native resolution before applying the image cap. Coordinates count full capture pixels, or pixels in the supplied capture_id or coordinate_space.";
        properties.insert("region".into(), region_schema(description));
    }
    if observation || crate::coordinate_space::accepts(tool_name) {
        let description = if observation {
            "Read region in this previous screenshot of the same target, without consuming it."
        } else {
            "Use the exact screenshot's pixels. A successful admission consumes this capture once, including for an entire drag path."
        };
        properties
            .entry("capture_id")
            .or_insert_with(|| json!({"type":"string","minLength":1,"description":description}));
        properties
            .entry(crate::coordinate_space::COORDINATE_SPACE_ARG)
            .or_insert_with(crate::coordinate_space::schema);
    }
    if crate::action_target::supports_typed_target(tool_name) {
        if let Some(target) = selector_schema(tool_name, "target") {
            properties.insert("target".into(), target);
        }
    }
    schema
}

/// Share the selector shapes with the SDK and the contract manifest.
pub(super) fn selector_schema(tool: &str, field: &str) -> Option<Value> {
    cua_driver_contract::tool_contract(tool)?.input_schema["properties"]
        .get(field)
        .cloned()
}

/// Centralised tool name → capability tokens map. Lookup is by name so
/// platform-specific tool modules don't have to declare their own
/// capabilities — keeps the additive-only contract tight and avoids
/// merge collisions with sibling agents touching the same tool files.
///
/// ### Vocabulary
/// Capability strings are dotted-namespace tokens. The canonical set
/// is (extend additively as new tools / surfaces ship — never rename
/// without bumping `CAPABILITY_VERSION`):
///
/// - `input.pointer.click`, `input.pointer.click.left`,
///   `input.pointer.click.right`, `input.pointer.click.double`,
///   `input.pointer.drag`, `input.pointer.scroll`,
///   `input.pointer.move`
/// - `input.scroll.coordinates` (the live scroll schema accepts numeric x/y;
///   does not imply focus-free background delivery)
/// - `input.keyboard.type`, `input.keyboard.hotkey`,
///   `input.keyboard.press`
/// - `input.delivery_mode` (the live tool schema accepts the shared
///   `background` / `foreground` delivery ladder)
/// - `screen.capture`, `screen.capture.window`,
///   `screen.dimensions`,
///   `screen.cursor.position`
/// - `accessibility.tree`, `accessibility.tree.structured`,
///   `accessibility.tree.bounded`, `accessibility.window_state`,
///   `accessibility.element_tokens` (Surface 6 — tool accepts the
///   opaque `element_token` arg)
/// - `app.launch`, `app.list`, `app.kill`, `window.list`,
///   `window.activate`, `window.frame.set`, `window.debug_info`
/// - `system.permissions.tcc`,
///   `system.permissions.tcc.accessibility`,
///   `system.permissions.tcc.screen_recording`
/// - `system.config.read`, `system.config.write`
/// - `session.lifecycle.start`, `session.lifecycle.read`,
///   `session.lifecycle.list`, `session.lifecycle.end`
/// - `agent_cursor.move`, `agent_cursor.set_enabled`,
///   `agent_cursor.set_badge`, `agent_cursor.state`
/// - `recording.start`, `recording.stop`, `recording.state`
/// - `browser.state`, `browser.prepare`, `browser.cdp`
/// - `driver.update_check`, `driver.probe`
///
/// Tools with no entry get `[]` — that's fine, it just means
/// downstream consumers fall back to matching by tool name for them.
pub fn default_capabilities_for(tool_name: &str) -> Vec<String> {
    if let Some(capabilities) = cua_driver_contract::tool_capabilities(tool_name) {
        return capabilities;
    }
    let caps: &[&str] = match tool_name {
        // ── input.pointer ────────────────────────────────────────────
        //
        // Surface 6: tools that accept the opaque `element_token` arg
        // claim the `accessibility.element_tokens` token so consumers can branch
        // on its presence — Hermes' wrapper currently does this by name
        // for each tool; the capability token removes that coupling.
        "parallel_mouse_drag" => &["input.pointer.drag"],
        // ── input.keyboard ───────────────────────────────────────────
        "set_value" => &[
            // Bulk-set an editable field's value — semantically a
            // typing surface, even though the implementation skips
            // per-key events.
            "input.keyboard.type",
            "accessibility.element_tokens",
        ],

        // ── accessibility / window state ─────────────────────────────
        "get_window_state" => &[
            "accessibility.window_state",
            "accessibility.tree",
            "accessibility.tree.structured",
            "accessibility.tree.bounded",
            // Surface 6: emits `element_token` on every structured
            // element entry — paired with the existing integer
            // `element_index`.
            "accessibility.element_tokens",
            "screen.capture",
            "screen.capture.window",
        ],
        "parse_visual_regions" => &["screen.perception.visual_regions"],

        // ── apps / windows ───────────────────────────────────────────
        "launch_app" => &["app.launch"],
        "list_apps" => &["app.list"],
        "kill_app" => &["app.kill"],
        "agent_display" => &["display.virtual"],
        "list_windows" => &["window.list"],
        "bring_to_front" => &["window.activate"],
        "set_window_frame" => &["window.frame.set"],
        "debug_window_info" => &["window.debug_info"],

        // ── permissions / config ─────────────────────────────────────
        // The macOS TCC tokens are claimed even on Windows/Linux —
        // `check_permissions` on those platforms still reports the
        // same accessibility/screen_recording booleans (mapped to the
        // platform's own permission model), so the capability surface
        // stays platform-agnostic.
        "check_permissions" => &[
            "system.permissions.tcc",
            "system.permissions.tcc.accessibility",
            "system.permissions.tcc.screen_recording",
        ],
        "get_config" => &["system.config.read"],
        "set_config" => &["system.config.write"],

        // ── recording ───────────────────────────────────────
        "start_recording" => &["recording.start"],
        "stop_recording" => &["recording.stop"],
        "get_recording_state" => &["recording.state"],
        "run_steps" => &["input.batch"],

        // ── browser-tool v1 (exact-or-refused CDP surface) ───────────
        // Additive tokens; see `crate::browser` for semantics. The
        // input tools claim distinct browser.* tokens (not the
        // input.pointer/keyboard families) because they act inside a
        // page via CDP, not on the OS input layer.
        "get_browser_state" => &["browser.state"],
        "browser_prepare" => &["browser.prepare"],
        "browser_cdp" => &["browser.cdp"],

        // ── driver self-service ──────────────────────────────────────
        "check_for_update" => &["driver.update_check"],
        "probe" => &["driver.probe"],

        // ── unsupported_platform stub & anything else ────────────────
        _ => &[],
    };
    caps.iter().map(|s| (*s).to_owned()).collect()
}

/// Capabilities advertised by a concrete runtime tool definition.
///
/// Most capabilities are stable properties of a tool name and come from the
/// typed portable contract (or the legacy runtime-only map). Delivery mode and
/// scroll coordinates are derived from the live schema. The typed desktop SDK
/// exposes a narrower, desktop-only input while the live schemas additionally accept
/// window-targeted `delivery_mode`. Deriving these tokens from the concrete
/// schema keeps `tools/list` truthful on every platform and prevents either
/// overclaiming a tool that cannot accept the field or omitting support from a
/// richer live schema.
pub fn advertised_capabilities_for(tool_name: &str, input_schema: &Value) -> Vec<String> {
    let mut capabilities = default_capabilities_for(tool_name);
    let accepts_delivery_mode = schema_accepts_delivery_mode(input_schema);
    if accepts_delivery_mode
        && !capabilities
            .iter()
            .any(|capability| capability == "input.delivery_mode")
    {
        capabilities.push("input.delivery_mode".into());
    }
    if tool_name == "scroll"
        && ["x", "y"].iter().all(|field| {
            matches!(
                input_schema["properties"][field]["type"].as_str(),
                Some("number" | "integer")
            )
        })
    {
        capabilities.push("input.scroll.coordinates".into());
    }
    capabilities
}

fn schema_accepts_delivery_mode(input_schema: &Value) -> bool {
    input_schema
        .pointer("/properties/delivery_mode")
        .is_some_and(Value::is_object)
}

/// Normalize delivery before policy, authorization, recording and execution.
/// A trusted foreground host supplies the default. A strict background
/// action overrides that default before authorization.
pub(crate) fn normalize_delivery_mode_args(tool: &ToolDef, args: &mut Value) {
    if !schema_accepts_delivery_mode(&tool.input_schema) {
        return;
    }
    let Some(arguments) = args.as_object_mut() else {
        return;
    };

    let Some(supplied) = arguments.get("delivery_mode") else {
        if crate::desktop_state::DesktopMode::foreground() {
            arguments.insert("delivery_mode".into(), Value::String("foreground".into()));
        }
        return;
    };
    let mode = if supplied
        .as_str()
        .is_some_and(|value| value.eq_ignore_ascii_case("foreground"))
    {
        "foreground"
    } else {
        "background"
    };

    arguments.insert("delivery_mode".to_owned(), Value::String(mode.to_owned()));
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The lean default MCP `tools/list`.
//!
//! Every tool schema a client lists is re-read by the model on every turn.
//! The full inventory is about 140 KB of names, descriptions and input
//! schemas (roughly 40k tokens), most of it for tools a GUI task rarely
//! needs: recording, cursor theming, configuration, session lifecycle, the
//! rare browser variants. This module shapes the list an MCP client gets
//! from `tools/list` so that its default is the core of the loop
//! (observe, act, batch, script, browser entry points) in compact form.
//!
//! What the lean list changes, and what it does not:
//!
//! - It is an **advertisement only**. `tools/call` still validates against,
//!   authorizes with and dispatches to the full registry, so an unlisted tool
//!   is still callable by name for a client that sends the call, and every
//!   policy, session, consent and risk check applies to it exactly as before.
//!   The SDK, the daemon socket, the CLI and the contract manifest keep the
//!   full inventory.
//! - Unlisted tools are named in the list's `hidden_tools` field and in the
//!   `get_guide` description, and `tools/list` returns everything with
//!   `{"profile": "full"}` or the environment `CUA_DRIVER_TOOLS=full`.
//!   `CUA_DRIVER_TOOLS=lean,name,...` (or `{"include": [...]}`) adds named
//!   tools to the lean list for a host whose model needs them.
//! - Listed tools keep their names, required arguments, descriptions and
//!   semantics. Advanced optional properties that the server still accepts are
//!   left out of the advertised schema. Prose is never cut.
//! - Metadata no model reads (`outputSchema`, `capabilities`, `risk`) is
//!   dropped from the lean entries; the structured results are unchanged.

use serde_json::{json, Map, Value};

/// Environment selecting the default profile: `full`, `lean` (the default), or
/// `lean,<tool>,<tool>...` to add tools to the lean list.
pub const ENV: &str = "CUA_DRIVER_TOOLS";

/// Tools in the lean list (those the running platform registers).
///
/// The loop: observe (`get_window_state`, `list_windows`, `list_apps`,
/// `zoom`, `get_desktop_state`), launch, act (`click`, `type_text`,
/// `press_key`, `hotkey`, `scroll`, `set_value`, `invoke_menu`,
/// `set_window_frame`), batch (`run_steps`, `run_script`), check
/// (`verify_state`, `check_permissions`), guidance (`get_guide`) and the
/// browser entry points. `double_click`, `right_click` and
/// `move_cursor` stay reachable through `run_steps` (the server instructions
/// route every action through it).
pub const CORE_TOOLS: &[&str] = &[
    "get_window_state",
    "list_windows",
    "list_apps",
    "launch_app",
    "zoom",
    "get_desktop_state",
    "click",
    "drag",
    "type_text",
    "press_key",
    "hotkey",
    "scroll",
    "set_value",
    "invoke_menu",
    "set_window_frame",
    "run_steps",
    "run_script",
    "verify_state",
    "check_permissions",
    "get_guide",
    "get_browser_state",
    "browser_prepare",
    "browser_click",
    "browser_type",
    "browser_pointer",
    "browser_navigate",
];

/// Optional input properties the server still accepts but the lean list does
/// not advertise: pin/consistency guards, a desktop target object that
/// duplicates `pid`/`window_id`, debugging aids and wait tuning. A property
/// that a tool lists as `required` is never dropped.
const ADVANCED_PROPERTIES: &[&str] = &[
    "target",
    "ui_tree_revision",
    "capture_id",
    "debug_image_out",
    "post_action_wait",
];

/// Which tools a `tools/list` answer carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Profile {
    /// Every registered, policy-listable tool with its full entry.
    Full,
    /// The core tools plus the named extras, compacted.
    Lean { include: Vec<String> },
}

impl Profile {
    /// The profile for one `tools/list` request: the request's `profile` (and
    /// `include`) win over [`ENV`]; the default is lean.
    pub fn resolve(params: Option<&Value>) -> Self {
        Self::resolve_from(params, std::env::var(ENV).ok().as_deref())
    }

    fn resolve_from(params: Option<&Value>, env: Option<&str>) -> Self {
        let from_env = env.map(Self::parse).unwrap_or(Self::Lean {
            include: Vec::new(),
        });
        let Some(profile) = params
            .and_then(|params| params.get("profile"))
            .and_then(Value::as_str)
        else {
            return Self::with_include(from_env, params);
        };
        match profile.trim().to_ascii_lowercase().as_str() {
            "full" | "all" => Self::Full,
            "lean" => Self::with_include(
                Self::Lean {
                    include: match from_env {
                        Self::Lean { include } => include,
                        Self::Full => Vec::new(),
                    },
                },
                params,
            ),
            _ => Self::with_include(from_env, params),
        }
    }

    fn with_include(profile: Self, params: Option<&Value>) -> Self {
        let Self::Lean { mut include } = profile else {
            return profile;
        };
        let named = params
            .and_then(|params| params.get("include"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str);
        for name in named {
            if !include.iter().any(|known| known == name) {
                include.push(name.to_owned());
            }
        }
        Self::Lean { include }
    }

    fn parse(value: &str) -> Self {
        let mut include = Vec::new();
        for part in value.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            match part.to_ascii_lowercase().as_str() {
                "full" | "all" => return Self::Full,
                "lean" => {}
                _ => include.push(part.to_owned()),
            }
        }
        Self::Lean { include }
    }
}

/// Shape a full `tools/list` result for an MCP client. `full` is the
/// registry's complete, policy-filtered list; anything that is not a list of
/// tool objects is returned unchanged.
pub fn shape_tools_list(full: Value, params: Option<&Value>) -> Value {
    shape_with(full, &Profile::resolve(params))
}

fn shape_with(full: Value, profile: &Profile) -> Value {
    let Profile::Lean { include } = profile else {
        return full;
    };
    let Some(tools) = full.get("tools").and_then(Value::as_array) else {
        return full;
    };
    let wanted = |name: &str| CORE_TOOLS.contains(&name) || include.iter().any(|n| n == name);
    let mut listed = Vec::new();
    let mut hidden = Vec::new();
    for tool in tools {
        let name = tool.get("name").and_then(Value::as_str).unwrap_or_default();
        if wanted(name) {
            listed.push(compact_entry(tool));
        } else {
            hidden.push(name.to_owned());
        }
    }
    for tool in &mut listed {
        if tool.get("name").and_then(Value::as_str) == Some("get_guide") && !hidden.is_empty() {
            note_hidden_tools(tool, &hidden);
        }
    }
    let mut shaped = full.as_object().cloned().unwrap_or_default();
    shaped.insert("tools".into(), Value::Array(listed));
    shaped.insert("profile".into(), json!("lean"));
    shaped.insert("hidden_tools".into(), json!(hidden));
    shaped.insert(
        "profile_hint".into(),
        json!(
            "Lean list. Unlisted tools stay callable by name; list all with \
             tools/list {\"profile\":\"full\"} or CUA_DRIVER_TOOLS=full."
        ),
    );
    Value::Object(shaped)
}

/// Name the unlisted tools in the one listed tool a model reads for help, so
/// a client that can call any tool by name knows what exists.
fn note_hidden_tools(guide: &mut Value, hidden: &[String]) {
    if let Some(description) = guide.get("description").and_then(Value::as_str) {
        let note = format!(
            " Also callable by name, not listed: {}. Their schemas: tools/list with profile \"full\".",
            hidden.join(", ")
        );
        guide["description"] = Value::String(format!("{description}{note}"));
    }
}

/// One lean entry: name, whole description, compacted input schema and
/// the behavioural annotations. `outputSchema`, `capabilities` and `risk`
/// are not read by a model and are left to the full profile.
fn compact_entry(tool: &Value) -> Value {
    let mut entry = Map::new();
    for key in ["name", "annotations", "deprecated"] {
        if let Some(value) = tool.get(key) {
            entry.insert(key.into(), value.clone());
        }
    }
    // Descriptions are kept whole: a cut one lost the semantics that tell the
    // model what a result means (measured: a cut `drag` doubled its calls).
    if let Some(description) = tool.get("description") {
        entry.insert("description".into(), description.clone());
    }
    if let Some(schema) = tool.get("inputSchema") {
        entry.insert("inputSchema".into(), compact_schema(schema));
    }
    Value::Object(entry)
}

fn compact_schema(schema: &Value) -> Value {
    let mut schema = schema.clone();
    let required: Vec<String> = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        for name in ADVANCED_PROPERTIES {
            if !required.iter().any(|r| r == name) {
                properties.remove(*name);
            }
        }
    }
    schema
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, description: &str, schema: Value) -> Value {
        json!({
            "name": name,
            "description": description,
            "inputSchema": schema,
            "annotations": {"readOnlyHint": false},
            "capabilities": ["x"],
            "risk": {"class": "R1"},
            "outputSchema": {"type": "object"},
        })
    }

    fn full_list() -> Value {
        json!({
            "tools": [
                tool("click", "Click.", json!({
                    "type": "object",
                    "required": ["pid"],
                    "properties": {
                        "pid": {"type": "integer"},
                        "target": {"type": "object"},
                        "ui_tree_revision": {"type": "integer"}
                    }
                })),
                tool("set_agent_cursor_theme", "Theme.", json!({"type": "object"})),
                tool("get_guide", "Guides.", json!({"type": "object"})),
            ],
            "capability_version": "1",
        })
    }

    fn names(list: &Value) -> Vec<&str> {
        list["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn lean_is_the_default_and_hides_the_rest() {
        let shaped = shape_with(full_list(), &Profile::resolve_from(None, None));
        assert_eq!(names(&shaped), ["click", "get_guide"]);
        assert_eq!(shaped["hidden_tools"], json!(["set_agent_cursor_theme"]));
        assert_eq!(shaped["profile"], "lean");
        assert_eq!(shaped["capability_version"], "1");
        let guide = shaped["tools"][1]["description"].as_str().unwrap();
        assert!(guide.contains("set_agent_cursor_theme"), "{guide}");
    }

    #[test]
    fn lean_entries_drop_model_invisible_metadata_and_advanced_properties() {
        let shaped = shape_with(full_list(), &Profile::resolve_from(None, None));
        let click = &shaped["tools"][0];
        for key in ["outputSchema", "capabilities", "risk"] {
            assert!(click.get(key).is_none(), "{key}");
        }
        assert_eq!(click["annotations"]["readOnlyHint"], false);
        let properties = click["inputSchema"]["properties"].as_object().unwrap();
        assert!(properties.contains_key("pid"));
        assert!(!properties.contains_key("target"));
        assert!(!properties.contains_key("ui_tree_revision"));
        assert_eq!(click["inputSchema"]["required"], json!(["pid"]));
    }

    #[test]
    fn a_required_advanced_property_is_kept() {
        let list = json!({"tools": [tool("click", "c", json!({
            "type": "object",
            "required": ["target"],
            "properties": {"target": {"type": "object"}}
        }))]});
        let shaped = shape_with(list, &Profile::resolve_from(None, None));
        assert!(shaped["tools"][0]["inputSchema"]["properties"]["target"].is_object());
    }

    #[test]
    fn the_full_profile_is_the_registry_list_unchanged() {
        for (params, env) in [
            (Some(json!({"profile": "full"})), None),
            (None, Some("full")),
            (Some(json!({"profile": "FULL"})), Some("lean")),
        ] {
            let profile = Profile::resolve_from(params.as_ref(), env);
            assert_eq!(profile, Profile::Full);
            assert_eq!(shape_with(full_list(), &profile), full_list());
        }
    }

    #[test]
    fn the_request_beats_the_environment() {
        let lean = Profile::resolve_from(Some(&json!({"profile": "lean"})), Some("full"));
        assert_eq!(lean, Profile::Lean { include: vec![] });
        let full = Profile::resolve_from(Some(&json!({"profile": "full"})), Some("lean"));
        assert_eq!(full, Profile::Full);
    }

    #[test]
    fn extras_come_from_the_environment_or_the_request() {
        let env = Profile::resolve_from(None, Some("lean, set_agent_cursor_theme"));
        let shaped = shape_with(full_list(), &env);
        assert_eq!(
            names(&shaped),
            ["click", "set_agent_cursor_theme", "get_guide"]
        );
        assert_eq!(shaped["hidden_tools"], json!([]));
        let request =
            Profile::resolve_from(Some(&json!({"include": ["set_agent_cursor_theme"]})), None);
        assert_eq!(
            names(&shape_with(full_list(), &request)),
            ["click", "set_agent_cursor_theme", "get_guide"]
        );
    }

    #[test]
    fn unrecognized_input_falls_back_to_lean() {
        assert_eq!(
            Profile::resolve_from(Some(&json!({"profile": 7})), Some("")),
            Profile::Lean { include: vec![] }
        );
        assert_eq!(
            Profile::resolve_from(Some(&json!({"profile": "wat"})), None),
            Profile::Lean { include: vec![] }
        );
    }

    #[test]
    fn a_list_without_tools_passes_through() {
        let odd = json!({"nope": 1});
        assert_eq!(
            shape_with(odd.clone(), &Profile::resolve_from(None, None)),
            odd
        );
    }

    #[test]
    fn descriptions_and_property_text_are_kept_whole() {
        let long = "Sentence. ".repeat(300);
        let list = json!({"tools": [tool("click", &long, json!({
            "type": "object",
            "properties": {"pid": {"type": "integer", "description": long}}
        }))]});
        let shaped = shape_with(list, &Profile::resolve_from(None, None));
        assert_eq!(shaped["tools"][0]["description"], long.as_str());
        assert_eq!(
            shaped["tools"][0]["inputSchema"]["properties"]["pid"]["description"],
            long.as_str()
        );
    }

    #[test]
    fn every_core_tool_name_is_unique() {
        let mut seen = std::collections::BTreeSet::new();
        for name in CORE_TOOLS {
            assert!(seen.insert(*name), "{name} listed twice");
        }
    }
}

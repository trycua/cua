// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Shared tool-argument extraction helpers.
//!
//! Every tool in every platform crate does the same dance to pull
//! pid / window_id / element_index / text / etc. out of the inbound
//! JSON `Value`. Before this module they were 4-line `match` blocks
//! repeated 200+ times across the codebase with subtly different
//! error wording. The trait below consolidates those into one
//! consistent shape.
//!
//! Two flavours of accessor:
//!
//! - `require_*` — bails with a `ToolResult::error` if the field is
//!   missing or the wrong type. Narrowing casts (i64 → i32, u64 → u32)
//!   go through `try_from` and surface an actionable range error
//!   instead of silently truncating.
//! - `opt_*` — returns `Option<T>` / `Result<Option<T>>` for callers
//!   that already have a sensible default. Range-checked variants
//!   return `Result<Option<T>>` because "the user passed a value but
//!   it's out of range" is still an error, just one we don't enforce
//!   when the field is absent.
//!
//! Error message format: `"Missing required {kind} field: {name}"`.
//! Used uniformly so MCP clients can pattern-match the wording.
//!
//! See `libs/cua-driver/rust/docs/dedup-audit.md` for the audit trail
//! that motivated this extraction.

use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::protocol::ToolResult;

/// Deserialize one transport-free Rust input type from MCP arguments.
///
/// Published SDK tools use this before invoking platform behavior, so the
/// generated schema and the live parser share the same Rust definition.
pub fn parse_typed_input<T: DeserializeOwned>(
    tool_name: &str,
    mut args: Value,
) -> Result<T, ToolResult> {
    // Public callers cannot supply reserved arguments: ingress strips them
    // before trusted session/approval context is injected. Keep that internal
    // transport metadata out of the transport-free contract types as well.
    sanitize_reserved_args(&mut args);
    serde_json::from_value(args).map_err(|error| {
        ToolResult::error(format!("{tool_name}: invalid arguments: {error}")).with_structured(
            json!({
                "code": "invalid_arguments",
                "tool": tool_name,
                "detail": error.to_string(),
            }),
        )
    })
}

pub fn desktop_state_input(
    args: Value,
) -> Result<cua_driver_contract::GetDesktopStateInput, ToolResult> {
    use cua_driver_contract::{GetDesktopStateInput, ToolInput};
    let input: GetDesktopStateInput = parse_typed_input(GetDesktopStateInput::TOOL_NAME, args)?;
    input.validate().map_err(|detail| {
        crate::os::Refusal::new(crate::os::RefusalCode::InvalidArguments, detail)
    })?;
    Ok(input)
}

/// Deserialize the portable portion of a richer live tool input.
///
/// Platform handlers may accept window-targeting or diagnostic fields that are
/// intentionally absent from the generated cross-platform SDK method. This
/// projects only fields owned by the portable Rust type, then deserializes that
/// type so both surfaces share field names, types, enums, and defaults without
/// rejecting legitimate platform-rich arguments.
pub fn parse_typed_projection<T: cua_driver_contract::ToolInput>(
    tool_name: &str,
    args: &Value,
) -> Result<T, ToolResult> {
    let Some(source) = args.as_object() else {
        return parse_typed_input(tool_name, args.clone());
    };
    let properties = cua_driver_contract::tool_input_fields(T::TOOL_NAME)
        .expect("typed tool input is indexed in the published contract");
    let projected = source
        .iter()
        .filter(|(name, _)| properties.contains(*name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    parse_typed_input(tool_name, Value::Object(projected))
}

/// A null count is treated as omitted for an ordinary click. A hold rejects
/// explicit nulls in either spelling before normalization can erase them.
pub(crate) fn click_press(
    object: &serde_json::Map<String, Value>,
) -> Result<(Option<u64>, Option<crate::os::Hold>), &'static str> {
    use crate::os::Hold;

    const INVALID_COUNT: &str =
        "click.count must be an integer from 1 to 3 (1 = single, 2 = double, 3 = triple click).";
    let parse_count = |value: Option<&Value>| match value {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .or_else(|| v.as_str()?.trim().parse::<u64>().ok())
            .filter(|n| (1..=3).contains(n))
            .map(Some)
            .ok_or(INVALID_COUNT),
    };
    let raw_count = object.get("count");
    let raw_alias = object.get("click_count");
    let count = match (parse_count(raw_count)?, parse_count(raw_alias)?) {
        (Some(c), Some(a)) if c != a => {
            return Err(
                "click accepts either `count` or `click_count` (1-3), not conflicting values.",
            );
        }
        (count, alias) => count.or(alias),
    };
    let hold = match object.get("hold") {
        None => None,
        Some(v) if v == "down" => Some(Hold::Down),
        Some(v) if v == "up" => Some(Hold::Up),
        _ => return Err("click.hold must be down or up."),
    };
    if hold.is_some()
        && (matches!(raw_count, Some(Value::Null))
            || matches!(raw_alias, Some(Value::Null))
            || count.is_some_and(|n| n != 1)
            || object.get("action").is_some_and(|v| v != "press")
            || object
                .get("modifier")
                .is_some_and(|v| v.as_array().is_none_or(|a| !a.is_empty())))
    {
        return Err("click.hold requires one unmodified press.");
    }
    Ok((count, hold))
}

fn project_legacy_click(
    source: &serde_json::Map<String, Value>,
) -> (serde_json::Map<String, Value>, bool) {
    let mut projected = serde_json::Map::new();
    let mut has_press_arg = false;
    for (name, value) in source {
        match name.as_str() {
            "x" | "y" | "target" | "session" | "button" => {
                projected.insert(name.clone(), value.clone());
            }
            "count" | "click_count" | "hold" => has_press_arg = true,
            _ => {}
        }
    }
    (projected, has_press_arg)
}

/// Keep the released desktop-coordinate wire parser independent of the SDK's
/// explicit addressing API. Native handlers still accept legacy scope/defaults.
pub fn parse_legacy_click_input(
    args: &Value,
) -> Result<cua_driver_contract::LegacyClickInput, ToolResult> {
    let Some(source) = args.as_object() else {
        return parse_typed_input("click", args.clone());
    };
    let (mut projected, has_press_arg) = project_legacy_click(source);
    if has_press_arg {
        let (count, _) = click_press(source).map_err(|msg| {
            ToolResult::error(msg).with_structured(serde_json::json!({"code": "invalid_arguments"}))
        })?;
        if let Some(n) = count {
            projected.insert("count".to_owned(), Value::from(n));
        }
    }
    parse_typed_input("click", Value::Object(projected))
}

/// Reuse a count already validated by `click_press` on the desktop click path.
pub(crate) fn parse_legacy_click_with_count(
    args: &Value,
    count: Option<u64>,
) -> Result<cua_driver_contract::LegacyClickInput, ToolResult> {
    let Some(source) = args.as_object() else {
        return parse_typed_input("click", args.clone());
    };
    let (mut projected, _) = project_legacy_click(source);
    if let Some(n) = count {
        projected.insert("count".to_owned(), Value::from(n));
    }
    parse_typed_input("click", Value::Object(projected))
}

/// A hover must never silently ignore a click argument. Only an explicit desktop target can move the real pointer.
pub fn hover_point(args: &Value) -> Result<(f64, f64), ToolResult> {
    let x = args.require_f64("x")?;
    let y = args.require_f64("y")?;
    if [
        "count",
        "click_count",
        "modifier",
        "modifiers",
        "element_token",
        "element_index",
        "hold",
        "action",
        "debug_image_out",
        "coordinate_frame",
    ]
    .iter()
    .any(|key| args.get(key).is_some_and(|v| !v.is_null()))
        || args.get("pid").is_some() != args.get("window_id").is_some()
    {
        return Err(ToolResult::error(
            "Hover requires x and y, without a click count, modifiers, hold or element action.",
        )
        .with_structured(serde_json::json!({"code":"invalid_arguments"})));
    }
    Ok((x, y))
}

/// Remove transport-reserved arguments supplied by a public caller. Trusted
/// ingress code calls this before injecting session or approval context, so a
/// tool request cannot forge underscore-prefixed transport evidence.
pub fn sanitize_reserved_args(args: &mut Value) {
    if let Some(object) = args.as_object_mut() {
        object.retain(|key, _| !key.starts_with('_'));
    }
}

#[cfg(test)]
mod reserved_args_tests {
    use super::{parse_legacy_click_input, parse_typed_input, sanitize_reserved_args};
    use cua_driver_contract::{ClickButton, GetDesktopStateInput, SetWindowFrameInput};
    use serde_json::json;

    #[test]
    fn removes_all_top_level_reserved_arguments_only() {
        let mut args = json!({
            "pid": 42,
            "_session_id": "forged",
            "_observation_only": true,
            "_cua_browser_prepare_mcp_host_approved": true,
            "profile": {"mode": "isolated_new", "_future_public_field": "retained"}
        });
        sanitize_reserved_args(&mut args);
        assert_eq!(
            args,
            json!({
                "pid": 42,
                "profile": {"mode": "isolated_new", "_future_public_field": "retained"}
            })
        );
    }

    #[test]
    fn typed_input_ignores_trusted_transport_metadata_but_rejects_public_unknown_fields() {
        let input = parse_typed_input::<GetDesktopStateInput>(
            "get_desktop_state",
            json!({"session": "public", "_session_id": "trusted"}),
        )
        .expect("trusted transport metadata is not part of the public contract");
        assert_eq!(input.session.as_deref(), Some("public"));

        let error = parse_typed_input::<GetDesktopStateInput>(
            "get_desktop_state",
            json!({"pid": 42, "_session_id": "trusted"}),
        )
        .expect_err("ordinary unknown fields remain invalid");
        assert_eq!(error.is_error, Some(true));
        assert!(matches!(
            &error.content[0],
            crate::protocol::Content::Text { text, .. }
                if text.contains("unknown field `pid`")
        ));
    }

    #[test]
    fn set_window_frame_typed_input_accepts_namespaced_session_metadata() {
        let input = parse_typed_input::<SetWindowFrameInput>(
            "set_window_frame",
            json!({
                "pid": 42,
                "window_id": 84,
                "x": 10,
                "y": 20,
                "width": 800,
                "height": 600,
                "session": "window-layout",
                "_public_session_label": "window-layout",
                "_session_id": "__cua_runtime_test:window-layout",
                "_transport_session_id": "transport-1"
            }),
        )
        .expect("trusted session metadata is not part of the public contract");

        assert_eq!(input.pid, 42);
        assert_eq!(input.window_id, 84);
        assert_eq!(input.session.as_deref(), Some("window-layout"));
    }

    #[test]
    fn legacy_click_projection_preserves_wire_defaults_and_validates_coordinates() {
        let input = parse_legacy_click_input(&json!({
            "x": 10,
            "y": 20.5,
            "scope": "desktop",
            "button": "right",
            "pid": 42,
            "delivery_mode": "foreground"
        }))
        .expect("rich fields are projected away");
        assert_eq!(input.x, 10.0);
        assert_eq!(input.button, Some(ClickButton::Right));

        assert!(input.target.is_none());
        let error =
            parse_legacy_click_input(&json!({"x": "10", "y": 20, "scope": "desktop", "pid": 42}))
                .expect_err("portable field types are still enforced");
        assert_eq!(error.is_error, Some(true));
        assert_eq!(
            error
                .structured_content
                .as_ref()
                .and_then(|value| value.get("code")),
            Some(&json!("invalid_arguments"))
        );
    }

    #[test]
    fn legacy_click_projection_validates_counts_before_deserialization() {
        for args in [
            json!({"x": 5, "y": 6, "click_count": 3}),
            json!({"x": 5, "y": 6, "click_count": "3"}),
            json!({"x": 5, "y": 6, "count": "3", "click_count": 3}),
            json!({"x": 5, "y": 6, "count": 3, "click_count": " 3 "}),
        ] {
            let input = parse_legacy_click_input(&args).unwrap();
            assert_eq!(input.count, Some(3), "{args}");
        }
        for args in [
            json!({"x": 5, "y": 6, "count": 0}),
            json!({"x": 5, "y": 6, "count": 4}),
            json!({"x": 5, "y": 6, "click_count": 0}),
            json!({"x": 5, "y": 6, "click_count": 4}),
            json!({"x": 5, "y": 6, "click_count": 3.0}),
            json!({"x": 5, "y": 6, "count": "two"}),
            json!({"x": 5, "y": 6, "count": 1, "click_count": 3}),
            json!({"x": 5, "y": 6, "count": "1", "click_count": 3}),
            json!({"x": 5, "y": 6, "hold": "down", "count": null}),
            json!({"x": 5, "y": 6, "hold": "down", "click_count": 2}),
        ] {
            let error = parse_legacy_click_input(&args).unwrap_err();
            assert_eq!(
                error.structured_content.unwrap()["code"],
                "invalid_arguments",
                "{args}"
            );
        }
    }
}

/// Format the canonical "missing required field" error.
#[inline]
fn missing(kind: &str, name: &str) -> ToolResult {
    ToolResult::error(format!("Missing required {kind} field: {name}"))
}

/// Format the canonical out-of-range error for narrowing casts.
#[inline]
fn out_of_range(kind: &str, name: &str, raw: i128) -> ToolResult {
    ToolResult::error(format!("Field {name} is out of range for {kind}: {raw}"))
}

/// Extension trait on `&serde_json::Value` (the MCP `arguments` blob)
/// that provides typed, error-formatted accessors for every field
/// shape the tool surface uses.
pub trait ArgsExt {
    // ── Required scalars ──────────────────────────────────────────────────
    fn require_i32(&self, name: &str) -> Result<i32, ToolResult>;
    fn require_i64(&self, name: &str) -> Result<i64, ToolResult>;
    fn require_u32(&self, name: &str) -> Result<u32, ToolResult>;
    fn require_u64(&self, name: &str) -> Result<u64, ToolResult>;
    fn require_f64(&self, name: &str) -> Result<f64, ToolResult>;
    fn require_str(&self, name: &str) -> Result<String, ToolResult>;

    // ── Optional scalars ──────────────────────────────────────────────────
    fn opt_u64(&self, name: &str) -> Option<u64>;
    fn opt_i64(&self, name: &str) -> Option<i64>;
    fn opt_f64(&self, name: &str) -> Option<f64>;
    fn opt_str(&self, name: &str) -> Option<String>;
    fn opt_bool(&self, name: &str) -> Option<bool>;

    // ── Default-fallback scalars (the most common pattern) ────────────────
    fn u64_or(&self, name: &str, default: u64) -> u64;
    fn str_or<'a>(&'a self, name: &str, default: &'a str) -> String;
    fn bool_or(&self, name: &str, default: bool) -> bool;

    // ── Arrays ────────────────────────────────────────────────────────────
    /// Extract an array of strings (for `modifiers`, `keys`, `urls`,
    /// `attributes`, etc.). Empty if the field is absent or null. Anything
    /// else is refused, never dropped: a chord without its modifiers or a
    /// launch without its URL is a different action.
    fn str_array(&self, name: &str) -> Result<Vec<String>, ToolResult>;
}

impl ArgsExt for Value {
    fn require_i32(&self, name: &str) -> Result<i32, ToolResult> {
        let raw = self
            .get(name)
            .and_then(|v| v.as_i64())
            .ok_or_else(|| missing("integer", name))?;
        i32::try_from(raw).map_err(|_| out_of_range("i32", name, raw as i128))
    }

    fn require_i64(&self, name: &str) -> Result<i64, ToolResult> {
        self.get(name)
            .and_then(|v| v.as_i64())
            .ok_or_else(|| missing("integer", name))
    }

    fn require_u32(&self, name: &str) -> Result<u32, ToolResult> {
        let raw = self
            .get(name)
            .and_then(|v| v.as_u64())
            .ok_or_else(|| missing("integer", name))?;
        u32::try_from(raw).map_err(|_| out_of_range("u32", name, raw as i128))
    }

    fn require_u64(&self, name: &str) -> Result<u64, ToolResult> {
        self.get(name)
            .and_then(|v| v.as_u64())
            .ok_or_else(|| missing("integer", name))
    }

    fn require_f64(&self, name: &str) -> Result<f64, ToolResult> {
        self.get(name)
            .and_then(|v| v.as_f64())
            .ok_or_else(|| missing("number", name))
    }

    fn require_str(&self, name: &str) -> Result<String, ToolResult> {
        self.get(name)
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .ok_or_else(|| missing("string", name))
    }

    fn opt_u64(&self, name: &str) -> Option<u64> {
        self.get(name).and_then(|v| v.as_u64())
    }

    fn opt_i64(&self, name: &str) -> Option<i64> {
        self.get(name).and_then(|v| v.as_i64())
    }

    fn opt_f64(&self, name: &str) -> Option<f64> {
        self.get(name).and_then(|v| v.as_f64())
    }

    fn opt_str(&self, name: &str) -> Option<String> {
        self.get(name).and_then(|v| v.as_str()).map(str::to_owned)
    }

    fn opt_bool(&self, name: &str) -> Option<bool> {
        self.get(name).and_then(|v| v.as_bool())
    }

    fn u64_or(&self, name: &str, default: u64) -> u64 {
        self.opt_u64(name).unwrap_or(default)
    }

    fn str_or<'a>(&'a self, name: &str, default: &'a str) -> String {
        self.opt_str(name).unwrap_or_else(|| default.to_owned())
    }

    fn bool_or(&self, name: &str, default: bool) -> bool {
        self.opt_bool(name).unwrap_or(default)
    }

    fn str_array(&self, name: &str) -> Result<Vec<String>, ToolResult> {
        let Some(value) = self.get(name).filter(|value| !value.is_null()) else {
            return Ok(Vec::new());
        };
        let strings = value.as_array().and_then(|items| {
            let strings = items.iter().map(|item| item.as_str().map(str::to_owned));
            strings.collect()
        });
        strings.ok_or_else(|| {
            ToolResult::error(format!(
                "{name} must be an array of strings, even for a single value. Nothing was done."
            ))
            .with_structured(json!({"code": "invalid_arguments", "field": name}))
        })
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn require_i32_missing_returns_actionable_error() {
        let args = json!({});
        let err = args.require_i32("pid").unwrap_err();
        let body = format!("{:?}", err.content[0]);
        assert!(body.contains("Missing required integer field: pid"));
    }

    #[test]
    fn require_i32_out_of_range_rejected() {
        // i32::MAX + 1 doesn't fit in i32.
        let args = json!({ "pid": (i32::MAX as i64) + 1 });
        let err = args.require_i32("pid").unwrap_err();
        let body = format!("{:?}", err.content[0]);
        assert!(body.contains("out of range for i32"));
    }

    #[test]
    fn require_u32_out_of_range_rejected() {
        let args = json!({ "window_id": (u32::MAX as u64) + 1 });
        let err = args.require_u32("window_id").unwrap_err();
        let body = format!("{:?}", err.content[0]);
        assert!(body.contains("out of range for u32"));
    }

    #[test]
    fn require_str_missing_says_string() {
        let args = json!({});
        let err = args.require_str("text").unwrap_err();
        let body = format!("{:?}", err.content[0]);
        assert!(body.contains("Missing required string field: text"));
    }

    #[test]
    fn str_array_handles_absent_and_non_string_entries() {
        for args in [json!({}), json!({ "modifiers": null })] {
            assert_eq!(args.str_array("modifiers").unwrap(), Vec::<String>::new());
        }

        let args = json!({ "modifiers": ["ctrl", "shift", "alt"] });
        assert_eq!(
            args.str_array("modifiers").unwrap(),
            vec!["ctrl".to_owned(), "shift".to_owned(), "alt".to_owned()]
        );

        for malformed in [json!("ctrl"), json!(["ctrl", "shift", 42, "alt"])] {
            let args = json!({ "modifiers": malformed });
            let refusal = args.str_array("modifiers").unwrap_err();
            let refusal = refusal.structured_content.unwrap();
            assert_eq!(refusal["code"], "invalid_arguments", "{args}");
            assert_eq!(refusal["field"], "modifiers");
        }
    }
}

/// Description of the `app` filter that `list_windows` accepts on every
/// platform.
pub const LIST_WINDOWS_APP_FILTER_DESCRIPTION: &str = "Only windows of apps with a name that contains this text (case-insensitive), or whose bundle id equals it. On macOS an app answers to its shown, possibly localized name and to its bundle's own name, so `Calculator` matches on every system language. Prefer this or `pid` over an unfiltered call, which returns every window on the host.";

/// Whether a window owned by an app with `names` (and, where known,
/// `bundle_id`) passes `list_windows`' `app` filter: a case-insensitive
/// substring of any of the names, or the exact bundle id. An empty filter
/// matches everything.
pub fn app_filter_matches(filter: &str, names: &[&str], bundle_id: Option<&str>) -> bool {
    let filter = filter.trim();
    if filter.is_empty() {
        return true;
    }
    if bundle_id.is_some_and(|id| id.eq_ignore_ascii_case(filter)) {
        return true;
    }
    let filter = filter.to_lowercase();
    names
        .iter()
        .any(|name| name.to_lowercase().contains(&filter))
}

#[cfg(test)]
mod app_filter_tests {
    use super::app_filter_matches;

    #[test]
    fn matches_name_substrings_and_exact_bundle_ids() {
        assert!(app_filter_matches("libreoffice", &["LibreOffice"], None));
        assert!(app_filter_matches("Office", &["LibreOffice"], None));
        assert!(app_filter_matches(
            "com.google.Chrome",
            &["Google Chrome"],
            Some("com.google.Chrome")
        ));
        assert!(app_filter_matches(
            "COM.GOOGLE.CHROME",
            &["Google Chrome"],
            Some("com.google.Chrome")
        ));
        assert!(app_filter_matches("  ", &["Anything"], None));
        assert!(!app_filter_matches(
            "Safari",
            &["Google Chrome"],
            Some("com.google.Chrome")
        ));
        assert!(!app_filter_matches("com.google", &["Finder"], None));
    }

    #[test]
    fn any_of_an_apps_names_matches() {
        let calculator = ["计算器", "Calculator"];
        let bundle_id = Some("com.apple.calculator");
        assert!(app_filter_matches("Calculator", &calculator, bundle_id));
        assert!(app_filter_matches("计算器", &calculator, bundle_id));
        assert!(app_filter_matches("calc", &calculator, bundle_id));
        assert!(!app_filter_matches("TextEdit", &calculator, bundle_id));
        assert!(!app_filter_matches("Calculator", &[], None));
    }
}

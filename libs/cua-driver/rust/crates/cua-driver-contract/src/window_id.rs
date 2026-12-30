// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Window ids on the JSON wire.
//!
//! A window id is a `u64`, and some compositors hash every id across the whole
//! 64-bit range. A JSON client that stores numbers as IEEE-754 doubles
//! (JavaScript and most model-side parsers) rounds any integer above
//! 2^53 - 1, so the id it reads back is not one the driver issued and
//! cannot address the window again (#5617).
//!
//! The MCP boundary therefore emits such an id as its exact decimal string,
//! keeps every smaller id a JSON integer, and accepts either form on input.
//! Clients that read results should accept both forms; see
//! [`window_id_from_json`].

use serde_json::Value;

/// The largest integer every IEEE-754 double represents exactly (2^53 - 1).
pub const MAX_SAFE_JSON_INTEGER: u64 = (1 << 53) - 1;

/// Pattern a decimal-string window id must match.
pub const DECIMAL_WINDOW_ID_PATTERN: &str = "^[0-9]+$";

/// Whether a JSON field name carries a window id: `window_id` itself or a
/// qualified one such as `focused_window_id`.
pub fn is_window_id_key(key: &str) -> bool {
    key == "window_id" || key.ends_with("_window_id")
}

/// Parse a window id given as a JSON integer or as a decimal string.
pub fn window_id_from_json(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => parse_decimal(text),
        _ => None,
    }
}

fn parse_decimal(text: &str) -> Option<u64> {
    let text = text.trim();
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// Rewrite every window id a JSON double would round into its exact decimal
/// string. Ids up to [`MAX_SAFE_JSON_INTEGER`] stay JSON integers, so the wire
/// form of every id a double already held exactly is unchanged.
pub fn stringify_unsafe_window_ids(value: &mut Value) {
    match value {
        Value::Object(object) => {
            for (key, field) in object.iter_mut() {
                if is_window_id_key(key) {
                    if let Some(id) = field.as_u64().filter(|id| *id > MAX_SAFE_JSON_INTEGER) {
                        *field = Value::String(id.to_string());
                        continue;
                    }
                }
                stringify_unsafe_window_ids(field);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(stringify_unsafe_window_ids),
        _ => {}
    }
}

/// Turn decimal-string window ids in tool arguments back into JSON integers,
/// at any depth (`target`, `drags[]`, ...), so every reader below the boundary
/// sees the `u64` it always has. A string that is not a decimal `u64` is left
/// for the tool's own validation to refuse.
///
/// Input schemas keep advertising `integer`: Vertex AI / Gemini clients reject
/// a type union (#4798), so the string form is accepted without being
/// advertised.
pub fn normalize_window_id_args(args: &mut Value) {
    match args {
        Value::Object(object) => {
            for (key, field) in object.iter_mut() {
                if is_window_id_key(key) {
                    if let Some(id) = field.as_str().and_then(parse_decimal) {
                        *field = Value::from(id);
                        continue;
                    }
                }
                if key == "include_window_ids" {
                    if let Some(ids) = field.as_array_mut() {
                        for item in ids {
                            if let Some(id) = item.as_str().and_then(parse_decimal) {
                                *item = Value::from(id);
                            }
                        }
                    }
                }
                normalize_window_id_args(field);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(normalize_window_id_args),
        _ => {}
    }
}

/// Let every integer window-id property in an advertised output schema also
/// accept the decimal string the boundary emits for ids above
/// [`MAX_SAFE_JSON_INTEGER`], so a strict client still accepts the result.
pub fn accept_decimal_window_ids(schema: &mut Value) {
    match schema {
        Value::Object(object) => {
            if let Some(Value::Object(properties)) = object.get_mut("properties") {
                for (key, property) in properties.iter_mut() {
                    if is_window_id_key(key) {
                        widen_integer_property(property);
                    }
                }
            }
            object.values_mut().for_each(accept_decimal_window_ids);
        }
        Value::Array(items) => items.iter_mut().for_each(accept_decimal_window_ids),
        _ => {}
    }
}

fn widen_integer_property(property: &mut Value) {
    let Some(object) = property.as_object_mut() else {
        return;
    };
    let widened = match object.get_mut("type") {
        Some(Value::String(kind)) if kind == "integer" => {
            object.insert(
                "type".into(),
                Value::Array(vec!["integer".into(), "string".into()]),
            );
            true
        }
        Some(Value::Array(kinds))
            if kinds.iter().any(|kind| kind == "integer")
                && !kinds.iter().any(|kind| kind == "string") =>
        {
            kinds.push("string".into());
            true
        }
        _ => false,
    };
    if widened {
        object
            .entry("pattern")
            .or_insert_with(|| DECIMAL_WINDOW_ID_PATTERN.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const UNSAFE_ID: u64 = 8_150_598_731_930_175_945;

    #[test]
    fn only_ids_a_double_would_round_become_strings() {
        let mut result = json!({
            "windows": [
                {"window_id": UNSAFE_ID, "pid": 7},
                {"window_id": MAX_SAFE_JSON_INTEGER, "pid": u64::MAX},
            ],
            "popup": {"window_id": MAX_SAFE_JSON_INTEGER + 1},
            "observed": {"focused_window_id": u64::MAX},
            "element_count": u64::MAX,
        });
        stringify_unsafe_window_ids(&mut result);
        assert_eq!(
            result,
            json!({
                "windows": [
                    {"window_id": "8150598731930175945", "pid": 7},
                    {"window_id": MAX_SAFE_JSON_INTEGER, "pid": u64::MAX},
                ],
                "popup": {"window_id": "9007199254740992"},
                "observed": {"focused_window_id": "18446744073709551615"},
                "element_count": u64::MAX,
            })
        );
    }

    #[test]
    fn the_emitted_id_survives_a_double_based_client_and_addresses_the_window() {
        let mut emitted = json!({"window_id": UNSAFE_ID});
        stringify_unsafe_window_ids(&mut emitted);
        // A double-based client keeps the string verbatim; the number would
        // have been rounded to a different id.
        assert_ne!((UNSAFE_ID as f64) as u64, UNSAFE_ID);
        let mut call = json!({"pid": 7, "window_id": emitted["window_id"].clone()});
        normalize_window_id_args(&mut call);
        assert_eq!(call, json!({"pid": 7, "window_id": UNSAFE_ID}));
    }

    #[test]
    fn decimal_string_arguments_become_integers_at_any_depth() {
        let mut args = json!({
            "window_id": "18446744073709551615",
            "target": {"kind": "window", "pid": 7, "window_id": " 9007199254740993 "},
            "drags": [{"window_id": "9007199254740993", "from_x": 1}],
            "text": "42",
        });
        normalize_window_id_args(&mut args);
        assert_eq!(
            args,
            json!({
                "window_id": u64::MAX,
                "target": {"kind": "window", "pid": 7, "window_id": 9_007_199_254_740_993_u64},
                "drags": [{"window_id": 9_007_199_254_740_993_u64, "from_x": 1}],
                "text": "42",
            })
        );
    }

    #[test]
    fn strings_that_are_not_a_u64_are_left_for_validation_to_refuse() {
        for bad in ["-1", "1e3", "0x10", "", "18446744073709551616", "12abc"] {
            let mut args = json!({"window_id": bad});
            normalize_window_id_args(&mut args);
            assert_eq!(args["window_id"], bad, "{bad}");
            assert_eq!(window_id_from_json(&json!(bad)), None, "{bad}");
        }
        assert_eq!(window_id_from_json(&json!("42")), Some(42));
        assert_eq!(window_id_from_json(&json!(42)), Some(42));
    }

    #[test]
    fn integer_window_id_properties_also_accept_a_decimal_string() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "window_id": {"type": "integer", "minimum": 0},
                "target": {"anyOf": [{"properties": {"window_id": {"type": ["integer", "null"]}}}]},
                "focused_window_id": {"type": "integer", "pattern": "^[1-9][0-9]*$"},
                "pid": {"type": "integer"},
            }
        });
        accept_decimal_window_ids(&mut schema);
        assert_eq!(
            schema["properties"]["window_id"],
            json!({"type": ["integer", "string"], "minimum": 0, "pattern": DECIMAL_WINDOW_ID_PATTERN})
        );
        assert_eq!(
            schema["properties"]["target"]["anyOf"][0]["properties"]["window_id"],
            json!({"type": ["integer", "null", "string"], "pattern": DECIMAL_WINDOW_ID_PATTERN})
        );
        assert_eq!(
            schema["properties"]["focused_window_id"]["pattern"],
            "^[1-9][0-9]*$"
        );
        assert_eq!(schema["properties"]["pid"], json!({"type": "integer"}));
    }
}

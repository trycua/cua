// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pinned, strictly read-only renderer observation script used by packed MCP's
//! `browser` tool. Both the caller and [`crate::session_manifest::SessionManifest`]
//! share this exact script and parameter validator so a manifest-scoped session
//! can run the built-in snapshot on an approved origin without ever admitting
//! arbitrary `Runtime.evaluate` code.

use serde_json::{json, Value};

/// Maximum number of Unicode scalar values accepted in a `view.js` query.
pub const MAX_VIEW_QUERY_CHARS: usize = 256;

/// Maximum timeout (ms) accepted for an internal `view.js` evaluation.
const MAX_VIEW_TIMEOUT_MS: u64 = 5_000;

/// Default timeout (ms) for an internal `view.js` evaluation.
const DEFAULT_VIEW_TIMEOUT_MS: u64 = 1_500;

const VIEW_JS: &str = include_str!("view.js");

/// Build the `Runtime.evaluate` params for the pinned read-only page snapshot.
pub fn view_params(query: Option<&str>) -> Value {
    let encoded = serde_json::to_string(query.unwrap_or_default())
        .expect("a Rust string always serializes to a JSON string");
    json!({
        "expression": format!("{VIEW_JS}({encoded})"),
        "returnByValue": true,
        "timeout": DEFAULT_VIEW_TIMEOUT_MS,
        "userGesture": false,
        "awaitPromise": false,
        "replMode": false,
        "includeCommandLineAPI": false,
    })
}

/// Return `true` only when `params` is an exact, read-only invocation of the
/// pinned [`VIEW_JS`] function with a single canonically JSON-encoded query
/// string and no unexpected or privileged `Runtime.evaluate` options.
pub fn is_internal_view_params(params: &Value) -> bool {
    let Some(object) = params.as_object() else {
        return false;
    };
    let mut has_expression = false;
    let mut has_return_by_value = false;
    for (key, value) in object {
        match key.as_str() {
            "expression" => {
                let Some(expr) = value.as_str() else {
                    return false;
                };
                if !is_internal_view_expression(expr) {
                    return false;
                }
                has_expression = true;
            }
            "returnByValue" => {
                if value.as_bool() != Some(true) {
                    return false;
                }
                has_return_by_value = true;
            }
            "timeout" => {
                let Some(ms) = value.as_u64() else {
                    return false;
                };
                if ms == 0 || ms > MAX_VIEW_TIMEOUT_MS {
                    return false;
                }
            }
            "userGesture" | "awaitPromise" | "replMode" | "includeCommandLineAPI" => {
                if value.as_bool() != Some(false) {
                    return false;
                }
            }
            "silent" => {
                if !value.is_boolean() {
                    return false;
                }
            }
            _ => return false,
        }
    }
    has_expression && has_return_by_value
}

fn is_internal_view_expression(expr: &str) -> bool {
    let Some(rest) = expr.strip_prefix(VIEW_JS) else {
        return false;
    };
    let Some(inner) = rest.strip_prefix('(').and_then(|s| s.strip_suffix(')')) else {
        return false;
    };
    let Ok(decoded) = serde_json::from_str::<String>(inner) else {
        return false;
    };
    decoded.chars().count() <= MAX_VIEW_QUERY_CHARS
        && serde_json::to_string(&decoded).ok().as_deref() == Some(inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_pinned_view_params_and_rejects_arbitrary_expressions_or_flags() {
        assert!(is_internal_view_params(&view_params(None)));
        assert!(is_internal_view_params(&view_params(Some("Save | Next"))));
        // Quotes, backslashes, and JS-like payloads stay JSON-encoded strings.
        assert!(is_internal_view_params(&view_params(Some(
            "foo\"); alert(1); //"
        ))));
        assert!(is_internal_view_params(&view_params(Some(
            &"a".repeat(MAX_VIEW_QUERY_CHARS)
        ))));

        // Overlong query is rejected.
        assert!(!is_internal_view_params(&view_params(Some(
            &"a".repeat(MAX_VIEW_QUERY_CHARS + 1)
        ))));

        // Trailing code / arbitrary JS is rejected.
        let mut tampered = view_params(None);
        tampered["expression"] = json!(format!(
            "{} + alert(1)",
            tampered["expression"].as_str().unwrap()
        ));
        assert!(!is_internal_view_params(&tampered));

        assert!(!is_internal_view_params(&json!({
            "expression": "document.cookie",
            "returnByValue": true
        })));
        assert!(!is_internal_view_params(&json!({
            "expression": format!("{VIEW_JS}( \"ok\" )"),
            "returnByValue": true
        })));
        assert!(!is_internal_view_params(&json!({
            "expression": format!("{VIEW_JS}(123)"),
            "returnByValue": true
        })));

        // Privileged or unknown options are rejected.
        for (key, value) in [
            ("userGesture", json!(true)),
            ("awaitPromise", json!(true)),
            ("replMode", json!(true)),
            ("includeCommandLineAPI", json!(true)),
            ("returnByValue", json!(false)),
            ("allowUnsafeEvalBlockedByCSP", json!(true)),
            ("contextId", json!(1)),
            ("timeout", json!(0)),
            ("timeout", json!(MAX_VIEW_TIMEOUT_MS + 1)),
        ] {
            let mut bad = view_params(None);
            bad[key] = value;
            assert!(!is_internal_view_params(&bad), "{key}: {bad}");
        }
    }
}

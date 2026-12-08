// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Per-client MCP result shaping for clients known to drop screenshots.
//!
//! Codex CLI projects an MCP `CallToolResult` into the model-visible tool
//! output with `CallToolResult::as_function_call_output_payload`
//! (`codex-rs/protocol/src/models.rs`, unchanged since rust-v0.147.0): when
//! `structuredContent` is present and non-null it is serialized to a JSON
//! string and returned as the *only* output, so every `content` block,
//! including `image`, is discarded. A result that carries an image plus
//! `structuredContent` therefore reaches a GPT model as JSON with no
//! screenshot. Only when `structuredContent` is absent does Codex convert the
//! `content` blocks, mapping `image` to an `input_image`.
//!
//! For a client that identifies itself as Codex (`initialize.clientInfo.name`
//! is `codex-mcp-client`), a result that carries an image block is reshaped so
//! the image survives:
//!
//! - `structuredContent` is removed and appended to `content` as one compact
//!   JSON text block, so the model keeps the fields it read before
//!   (`capture_id`, `snapshot_id`, `element_token`, ...) plus the image;
//! - base64-like strings of 4 KiB or more inside that JSON are replaced by a
//!   length note, and strings of 256 bytes or more that already appear
//!   verbatim in a text block are replaced by a pointer to it, so neither
//!   pixels nor a duplicated tree land in the text;
//! - `tools/list` omits `outputSchema` for the client, because an MCP client
//!   that validates results rejects a schema'd tool whose result has no
//!   `structuredContent`.
//!
//! Results without an image, and every other client, are untouched.
//! `CUA_DRIVER_MCP_CLIENT_PROFILE=codex|standard` overrides detection.

use serde_json::{json, Value};

use crate::protocol::{Request, Response, ResponseBody};

pub const CODEX_CLIENT_NAME: &str = "codex-mcp-client";
pub const PROFILE_ENV: &str = "CUA_DRIVER_MCP_CLIENT_PROFILE";

const BASE64_MIN_LEN: usize = 4096;
const DEDUPE_MIN_LEN: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClientProfile {
    #[default]
    Standard,
    Codex,
}

impl ClientProfile {
    /// The forced profile from [`PROFILE_ENV`], when set to a known value.
    pub fn from_env() -> Option<Self> {
        match std::env::var(PROFILE_ENV)
            .ok()?
            .to_ascii_lowercase()
            .as_str()
        {
            "codex" => Some(Self::Codex),
            "standard" => Some(Self::Standard),
            _ => None,
        }
    }

    /// Profile for the client that sent this `initialize`; `None` for any
    /// other request. The environment override wins over `clientInfo`.
    pub fn from_initialize(request: &Request) -> Option<Self> {
        let metadata = request.initialize_metadata()?;
        if let Some(forced) = Self::from_env() {
            return Some(forced);
        }
        Some(match metadata.client_name.as_deref() {
            Some(name) if name.eq_ignore_ascii_case(CODEX_CLIENT_NAME) => Self::Codex,
            _ => Self::Standard,
        })
    }

    /// Profile before any `initialize` is seen.
    pub fn initial() -> Self {
        Self::from_env().unwrap_or_default()
    }

    /// Reshape one response in place. `method` is the request's method.
    pub fn adapt(self, method: &str, response: &mut Response) {
        if self != Self::Codex {
            return;
        }
        let ResponseBody::Result { result } = &mut response.body else {
            return;
        };
        match method {
            "tools/list" => strip_output_schemas(result),
            "tools/call" => keep_images_visible(result),
            _ => {}
        }
    }
}

fn strip_output_schemas(result: &mut Value) {
    for tool in result
        .get_mut("tools")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        if let Some(tool) = tool.as_object_mut() {
            tool.remove("outputSchema");
        }
    }
}

fn is_image(block: &Value) -> bool {
    block.get("type").and_then(Value::as_str) == Some("image")
}

fn keep_images_visible(result: &mut Value) {
    let Some(object) = result.as_object_mut() else {
        return;
    };
    let has_image = object
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|content| content.iter().any(is_image));
    if !has_image {
        return;
    }
    let Some(mut structured) = object.remove("structuredContent") else {
        return;
    };
    if structured.is_null() {
        return;
    }
    let Some(content) = object.get_mut("content").and_then(Value::as_array_mut) else {
        return;
    };
    let texts: Vec<String> = content
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str).map(str::to_owned))
        .collect();
    compact(&mut structured, &texts);
    content.push(json!({
        "type": "text",
        "text": serde_json::to_string(&structured).unwrap_or_default(),
    }));
}

fn looks_like_base64(text: &str) -> bool {
    text.len() >= BASE64_MIN_LEN
        && text
            .bytes()
            .take(BASE64_MIN_LEN)
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
}

fn compact(value: &mut Value, texts: &[String]) {
    match value {
        Value::String(text) => {
            if looks_like_base64(text) {
                *value = Value::String(format!("[base64 omitted: {} chars]", text.len()));
            } else if text.len() >= DEDUPE_MIN_LEN
                && texts.iter().any(|t| t.contains(text.as_str()))
            {
                *value = Value::String("[same text as the text content above]".to_owned());
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| compact(item, texts)),
        Value::Object(map) => map.values_mut().for_each(|item| compact(item, texts)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(name: Option<&str>) -> Request {
        let mut params = json!({"protocolVersion": "2025-06-18", "capabilities": {}});
        if let Some(name) = name {
            params["clientInfo"] = json!({"name": name, "version": "1"});
        }
        serde_json::from_value(json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": params
        }))
        .unwrap()
    }

    fn result_of(response: Response) -> Value {
        match response.body {
            ResponseBody::Result { result } => result,
            ResponseBody::Error { .. } => panic!("error response"),
        }
    }

    fn screenshot_result() -> Value {
        json!({
            "content": [
                {"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png"},
                {"type": "text", "text": "desktop screenshot 1920x1080 px"}
            ],
            "structuredContent": {"capture_id": "c1", "screen_width": 1920},
            "isError": false
        })
    }

    #[test]
    fn detects_codex_by_client_name_only() {
        if std::env::var(PROFILE_ENV).is_ok() {
            return;
        }
        assert_eq!(
            ClientProfile::from_initialize(&request(Some("codex-mcp-client"))),
            Some(ClientProfile::Codex)
        );
        for other in [Some("claude-code"), Some("codex"), Some("cursor"), None] {
            assert_eq!(
                ClientProfile::from_initialize(&request(other)),
                Some(ClientProfile::Standard),
                "{other:?}"
            );
        }
        let not_initialize: Request =
            serde_json::from_value(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
                .unwrap();
        assert_eq!(ClientProfile::from_initialize(&not_initialize), None);
    }

    #[test]
    fn codex_image_result_drops_structured_content_and_keeps_it_as_text() {
        let mut r = Response::ok(json!(1), screenshot_result());
        ClientProfile::Codex.adapt("tools/call", &mut r);
        assert_eq!(
            result_of(r),
            json!({
                "content": [
                    {"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png"},
                    {"type": "text", "text": "desktop screenshot 1920x1080 px"},
                    {"type": "text", "text": "{\"capture_id\":\"c1\",\"screen_width\":1920}"}
                ],
                "isError": false
            })
        );
    }

    #[test]
    fn standard_client_result_is_unchanged() {
        let mut r = Response::ok(json!(1), screenshot_result());
        ClientProfile::Standard.adapt("tools/call", &mut r);
        assert_eq!(result_of(r), screenshot_result());
    }

    #[test]
    fn codex_result_without_an_image_is_unchanged() {
        let original = json!({
            "content": [{"type": "text", "text": "clicked"}],
            "structuredContent": {"effect": "unverifiable"},
            "isError": false
        });
        let mut r = Response::ok(json!(1), original.clone());
        ClientProfile::Codex.adapt("tools/call", &mut r);
        assert_eq!(result_of(r), original);
    }

    #[test]
    fn codex_text_never_carries_base64_or_a_duplicated_tree() {
        let tree = "- AXWindow \"Doc\"\n".repeat(40);
        let b64 = "A".repeat(5000);
        let mut r = Response::ok(
            json!(1),
            json!({
                "content": [
                    {"type": "text", "text": format!("tree:\n{tree}")},
                    {"type": "image", "data": b64.clone(), "mimeType": "image/png"}
                ],
                "structuredContent": {
                    "tree_markdown": tree, "screenshot_png_base64": b64, "pid": 7
                },
                "isError": false
            }),
        );
        ClientProfile::Codex.adapt("tools/call", &mut r);
        let result = result_of(r);
        assert_eq!(result["content"][1]["data"].as_str().unwrap().len(), 5000);
        assert_eq!(
            result["content"][2]["text"],
            "{\"pid\":7,\"screenshot_png_base64\":\"[base64 omitted: 5000 chars]\",\
             \"tree_markdown\":\"[same text as the text content above]\"}"
        );
    }

    #[test]
    fn codex_tools_list_has_no_output_schema_and_others_keep_it() {
        let list = json!({"tools": [
            {"name": "zoom", "inputSchema": {"type": "object"}, "outputSchema": {"type": "object"}}
        ]});
        let mut codex = Response::ok(json!(1), list.clone());
        ClientProfile::Codex.adapt("tools/list", &mut codex);
        assert_eq!(
            result_of(codex),
            json!({"tools": [{"name": "zoom", "inputSchema": {"type": "object"}}]})
        );
        let mut standard = Response::ok(json!(1), list.clone());
        ClientProfile::Standard.adapt("tools/list", &mut standard);
        assert_eq!(result_of(standard), list);
    }
}

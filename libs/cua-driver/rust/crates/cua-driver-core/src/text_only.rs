// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Text-only MCP sessions (`cua-driver mcp --text-only`).
//!
//! Some model endpoints reject any request that carries an image, including a
//! screenshot inside a tool result, and an image already in the conversation
//! history cannot be removed. A text-only session therefore guarantees, at the
//! stdio MCP boundary, that no image content block ever reaches the client:
//!
//! - every `tools/call` to a tool whose input schema accepts
//!   `include_screenshot` is sent with `include_screenshot: false`, so the
//!   driver skips capture where it can; and
//! - every image content block (and every embedded or linked image resource)
//!   left in a tool result is replaced with a text note, whichever tool or
//!   platform produced it.
//!
//! Text content and `structuredContent` (for example `snapshot_id` and
//! `element_token` values) pass through unchanged.

use serde_json::Value;

use crate::protocol::{Request, Response, ResponseBody};

/// Text that replaces each image block removed from a text-only session.
pub const OMITTED_IMAGE_NOTE: &str = "[image omitted: this Cua Driver MCP session is text-only \
(--text-only); use the accessibility tree and element_token values instead]";

/// Force `include_screenshot: false` on a `tools/call` request when the named
/// tool's advertised input schema accepts that argument.
pub fn prepare_tool_call(request: &mut Request, tools_list: &Value) {
    if request.method != "tools/call" {
        return;
    }
    let Some(params) = request.params.as_mut().and_then(Value::as_object_mut) else {
        return;
    };
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return;
    };
    if !tool_accepts_include_screenshot(tools_list, name) {
        return;
    }
    let arguments = params
        .entry("arguments")
        .or_insert_with(|| Value::Object(Default::default()));
    if let Some(arguments) = arguments.as_object_mut() {
        arguments.insert("include_screenshot".to_owned(), Value::Bool(false));
    }
}

fn tool_accepts_include_screenshot(tools_list: &Value, name: &str) -> bool {
    tools_list
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|tool| tool.get("name").and_then(Value::as_str) == Some(name))
        .and_then(|tool| tool.pointer("/inputSchema/properties/include_screenshot"))
        .is_some()
}

/// Replace every image content block in a successful JSON-RPC result with
/// [`OMITTED_IMAGE_NOTE`]. Error responses carry no content and are unchanged.
pub fn strip_images(response: &mut Response) {
    let ResponseBody::Result { result } = &mut response.body else {
        return;
    };
    let Some(content) = result.get_mut("content").and_then(Value::as_array_mut) else {
        return;
    };
    for block in content.iter_mut() {
        if is_image_block(block) {
            *block = serde_json::json!({ "type": "text", "text": OMITTED_IMAGE_NOTE });
        }
    }
}

fn is_image_block(block: &Value) -> bool {
    let is_image_mime = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .is_some_and(|mime| mime.to_ascii_lowercase().starts_with("image/"))
    };
    match block.get("type").and_then(Value::as_str) {
        Some("image") => true,
        Some("resource") => is_image_mime(block.pointer("/resource/mimeType")),
        Some("resource_link") => is_image_mime(block.get("mimeType")),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, arguments: Option<Value>) -> Request {
        let mut params = json!({ "name": name });
        if let Some(arguments) = arguments {
            params["arguments"] = arguments;
        }
        serde_json::from_value(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params
        }))
        .unwrap()
    }

    fn tools() -> Value {
        json!({"tools": [
            {"name": "get_window_state", "inputSchema": {"type": "object", "properties": {
                "pid": {"type": "integer"},
                "include_screenshot": {"type": "boolean"}
            }}},
            {"name": "click", "inputSchema": {"type": "object", "properties": {
                "pid": {"type": "integer"}
            }}}
        ]})
    }

    #[test]
    fn screenshot_argument_is_forced_off_only_where_the_schema_accepts_it() {
        let cases = [
            None,
            Some(json!({"pid": 7})),
            Some(json!({"pid": 7, "include_screenshot": true})),
        ];
        for arguments in cases {
            let mut request = call("get_window_state", arguments);
            prepare_tool_call(&mut request, &tools());
            assert_eq!(
                request.tool_call().unwrap().args["include_screenshot"],
                false
            );
        }
        let mut request = call("click", Some(json!({"pid": 7})));
        prepare_tool_call(&mut request, &tools());
        assert_eq!(request.tool_call().unwrap().args, json!({"pid": 7}));
    }

    #[test]
    fn image_blocks_become_text_notes_and_structured_content_survives() {
        let mut response = Response::ok(
            json!(1),
            json!({
                "content": [
                    {"type": "text", "text": "snapshot_id=s1"},
                    {"type": "image", "data": "AAAA", "mimeType": "image/png"},
                    {"type": "resource", "resource": {"uri": "file:///a.png", "mimeType": "image/png", "blob": "AAAA"}},
                    {"type": "resource_link", "uri": "file:///b.jpg", "mimeType": "IMAGE/JPEG"},
                    {"type": "resource", "resource": {"uri": "file:///c.txt", "mimeType": "text/plain", "text": "kept"}}
                ],
                "structuredContent": {"snapshot_id": "s1"}
            }),
        );
        strip_images(&mut response);
        let value = serde_json::to_value(&response).unwrap();
        let content = value["result"]["content"].as_array().unwrap();
        assert_eq!(content[0]["text"], "snapshot_id=s1");
        for block in &content[1..4] {
            assert_eq!(block, &json!({"type": "text", "text": OMITTED_IMAGE_NOTE}));
        }
        assert_eq!(content[4]["resource"]["text"], "kept");
        assert_eq!(value["result"]["structuredContent"]["snapshot_id"], "s1");
        assert!(!value.to_string().contains("AAAA"));
    }
}

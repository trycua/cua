// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Per-client `tools/list` and `tools/call` shape over the real stdio wire.
//!
//! Codex CLI replaces a result's `content` with `structuredContent` whenever
//! the latter is present, so a Codex client (`clientInfo.name` is
//! `codex-mcp-client`) gets tools without `outputSchema`; every other client
//! keeps the full contract. Image reshaping is covered by the unit tests in
//! `cua-driver-core/src/client_profile.rs` (no tool returns an image without
//! a desktop).

use cua_driver_testkit::RawDriver;
use serde_json::{json, Value};

fn spawn_as(client: &str) -> Option<RawDriver> {
    if std::env::var("CUA_DRIVER_MCP_CLIENT_PROFILE").is_ok() {
        return None;
    }
    let mut driver = RawDriver::spawn()?;
    driver.send(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": client, "version": "1" }
        }
    }));
    driver.recv();
    Some(driver)
}

fn tools(driver: &mut RawDriver) -> Vec<Value> {
    driver.send(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}));
    driver.recv()["result"]["tools"]
        .as_array()
        .expect("tools array")
        .clone()
}

#[test]
fn codex_tools_have_no_output_schema_and_other_tools_are_unchanged() {
    let (Some(mut codex), Some(mut claude)) =
        (spawn_as("codex-mcp-client"), spawn_as("claude-code"))
    else {
        return;
    };
    let codex_tools = tools(&mut codex);
    let claude_tools = tools(&mut claude);
    assert_eq!(codex_tools.len(), claude_tools.len());
    assert!(
        claude_tools.iter().any(|t| t.get("outputSchema").is_some()),
        "the standard contract advertises output schemas"
    );
    assert!(
        codex_tools.iter().all(|t| t.get("outputSchema").is_none()),
        "no Codex tool advertises an output schema"
    );
    let strip = |tools: &[Value]| -> Vec<Value> {
        tools
            .iter()
            .cloned()
            .map(|mut t| {
                t.as_object_mut().unwrap().remove("outputSchema");
                t
            })
            .collect()
    };
    assert_eq!(
        strip(&claude_tools),
        codex_tools,
        "only outputSchema differs between clients"
    );
}

#[test]
fn a_result_without_an_image_is_identical_for_both_clients() {
    let (Some(mut codex), Some(mut claude)) =
        (spawn_as("codex-mcp-client"), spawn_as("claude-code"))
    else {
        return;
    };
    let call = json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": {"name": "get_guide", "arguments": {"topic": "drag"}}
    });
    codex.send(&call);
    claude.send(&call);
    assert_eq!(codex.recv(), claude.recv());
}

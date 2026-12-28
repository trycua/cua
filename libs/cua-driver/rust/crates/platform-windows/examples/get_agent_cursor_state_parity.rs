// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Parity check for `get_agent_cursor_state`.

#[cfg(windows)]
pub mod support;

#[cfg(windows)]
fn main() {
    use serde_json::json;
    let mut client = support::Client::connect(4);

    let v = client.call("get_agent_cursor_state", json!({"session":"parity"}));
    let text = v
        .pointer("/result/content/0/text")
        .and_then(|t| t.as_str())
        .unwrap_or("");
    println!("State text: {text:?}");

    // Verify the canonical structuredContent shape.
    let sc = v.pointer("/result/structuredContent").unwrap();
    for k in &["session", "enabled", "position", "badge"] {
        assert!(sc.get(k).is_some(), "structuredContent missing {k}");
    }

    println!("\n✅ PASS: get_agent_cursor_state structuredContent matches the contract");
}

#[cfg(not(target_os = "windows"))]
fn main() {}

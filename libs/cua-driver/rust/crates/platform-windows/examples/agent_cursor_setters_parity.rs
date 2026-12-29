// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Exercise a session cursor update and its validation errors.

#[cfg(windows)]
pub mod support;

#[cfg(windows)]
fn main() {
    use serde_json::json;
    let mut client = support::Client::connect(4);

    let response = client.call("set_agent_cursor", json!({"session":"parity"}));
    assert_eq!(response["result"]["isError"], true);

    // Update visibility and badge together on one session.
    let updated = client.call(
        "set_agent_cursor",
        json!({"session":"parity","enabled":true,"badge":{"show_session_label":false}}),
    );
    println!("Update resp: {:?}", support::text(&updated));
    let state = &updated["result"]["structuredContent"];
    assert_eq!(state["enabled"], true);
    assert_eq!(state["badge"]["show_session_label"], false);

    // An unknown setting is a tool error.
    let unknown = client.call("set_agent_cursor", json!({"session":"parity","motion":{}}));
    let error = support::text(&unknown);
    assert!(
        error.contains("motion"),
        "Unknown-setting error wrong: {error:?}"
    );

    println!("\n✅ PASS: set_agent_cursor");
}

#[cfg(not(target_os = "windows"))]
fn main() {}

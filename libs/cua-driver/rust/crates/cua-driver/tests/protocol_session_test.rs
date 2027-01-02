// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Multi-client / multi-cursor / overlay session tests.
//!
//! Concurrent driver processes, per-cursor instance state, cross-process
//! isolation, and the live overlay render loop. Cursor settings are owned by
//! `protocol_schema_test::cursor_settings_are_applied`. Split out of the old monolithic `mcp_protocol_test.rs`;
//! mac/windows pairs merge and branch only where assertions differ.
//!
//! Note: the originals asserted process liveness with `child.try_wait()`.
//! `DaemonDriver` kills its daemon on drop and does not expose the handle, so
//! the liveness check is an equivalent request probe after a sleep.

#![cfg(any(target_os = "macos", target_os = "windows"))]

use cua_driver_testkit::DaemonDriver;

fn spawn_with_overlay() -> Option<DaemonDriver> {
    DaemonDriver::spawn_with_overlay_and_env(&[])
}

#[test]
#[cfg(any(target_os = "macos", target_os = "windows"))]
#[ignore = "host desktop: draws the agent-cursor overlay window on the real display; see libs/cua-driver/tests/manual-e2e-allowlist.txt"]
fn concurrent_multi_driver_isolation() {
    //! Two cua-driver processes running simultaneously with different declared
    //! sessions. Each process must retain its own session-owned cursor state.
    let Some(mut child_a) = spawn_with_overlay() else {
        return;
    };
    let Some(mut child_b) = spawn_with_overlay() else {
        return;
    };

    // Initialize both.
    assert!(
        !child_a.call_raw("start_session", serde_json::json!({"session":"alpha"}))["result"]
            ["isError"]
            .as_bool()
            .unwrap_or(false)
    );
    assert!(
        !child_b.call_raw("start_session", serde_json::json!({"session":"beta"}))["result"]
            ["isError"]
            .as_bool()
            .unwrap_or(false)
    );

    let resp_a = child_a.call_raw(
        "set_agent_cursor",
        serde_json::json!({"session":"alpha","enabled":true}),
    );
    let resp_b = child_b.call_raw(
        "set_agent_cursor",
        serde_json::json!({"session":"beta","enabled":false}),
    );
    assert!(
        resp_a["error"].is_null(),
        "Driver A set_agent_cursor failed: {resp_a:?}"
    );
    assert!(
        resp_b["error"].is_null(),
        "Driver B set_agent_cursor failed: {resp_b:?}"
    );

    // Each driver queries its own session-owned cursor state.
    let state_a = child_a.call_raw(
        "get_agent_cursor_state",
        serde_json::json!({"session":"alpha"}),
    );
    let state_b = child_b.call_raw(
        "get_agent_cursor_state",
        serde_json::json!({"session":"beta"}),
    );
    assert!(
        state_a["error"].is_null(),
        "Driver A get_agent_cursor_state failed: {state_a:?}"
    );
    assert!(
        state_b["error"].is_null(),
        "Driver B get_agent_cursor_state failed: {state_b:?}"
    );

    assert_eq!(
        state_a["result"]["structuredContent"]["enabled"].as_bool(),
        Some(true),
        "Session alpha should be enabled in driver A"
    );
    assert_eq!(
        state_b["result"]["structuredContent"]["enabled"].as_bool(),
        Some(false),
        "Session beta should be disabled in driver B"
    );

    // macOS additionally exercises hover on both drivers to confirm
    // neither crashes the other (the Windows variant stops after the state check).
    if !cfg!(target_os = "windows") {
        let mv_a = child_a.call_raw(
            "hover",
            serde_json::json!({"session":"alpha","x":100,"y":100}),
        );
        let mv_b = child_b.call_raw(
            "hover",
            serde_json::json!({"session":"beta","x":200,"y":200}),
        );
        assert!(
            !mv_a["result"]["isError"].as_bool().unwrap_or(false),
            "Driver A hover failed: {mv_a:?}"
        );
        assert!(
            !mv_b["result"]["isError"].as_bool().unwrap_or(false),
            "Driver B hover failed: {mv_b:?}"
        );

        // Both processes must survive the concurrent overlay moves: probe each
        // once more after the render loop ticks.
        std::thread::sleep(std::time::Duration::from_millis(100));
        for (label, driver) in [("A", &mut child_a), ("B", &mut child_b)] {
            let alive = driver.call_raw("get_config", serde_json::json!({}));
            assert!(
                alive["error"].is_null(),
                "Driver {label} crashed during concurrent cursor moves: {alive:?}"
            );
        }
    }
}

#[test]
#[cfg(any(target_os = "macos", target_os = "windows"))]
#[ignore = "host desktop: draws the agent-cursor overlay window on the real display; see libs/cua-driver/tests/manual-e2e-allowlist.txt"]
fn session_owned_cursor_state_is_independent() {
    let Some(mut driver) = spawn_with_overlay() else {
        return;
    };

    for session in ["agent1", "agent2"] {
        let response = driver.call_raw("start_session", serde_json::json!({"session":session}));
        assert!(
            !response["result"]["isError"].as_bool().unwrap_or(false),
            "start_session failed: {response:?}"
        );
    }

    let labelled = driver.call_raw(
        "set_agent_cursor",
        serde_json::json!({
            "session":"agent1","badge":{"show_session_label":false}
        }),
    );
    assert!(!labelled["result"]["isError"].as_bool().unwrap_or(false));

    let hidden = driver.call_raw(
        "set_agent_cursor",
        serde_json::json!({
            "session":"agent2","enabled":false
        }),
    );
    assert!(!hidden["result"]["isError"].as_bool().unwrap_or(false));

    for (session, expected_enabled, expected_label) in
        [("agent1", true, false), ("agent2", false, true)]
    {
        let response = driver.call_raw(
            "get_agent_cursor_state",
            serde_json::json!({"session":session}),
        );
        assert!(
            !response["result"]["isError"].as_bool().unwrap_or(false),
            "get_agent_cursor_state failed: {response:?}"
        );
        let state = &response["result"]["structuredContent"];
        assert_eq!(state["session"].as_str(), Some(session));
        assert_eq!(state["enabled"].as_bool(), Some(expected_enabled));
        assert_eq!(
            state["badge"]["show_session_label"].as_bool(),
            Some(expected_label)
        );
    }
}

#[test]
#[cfg(any(target_os = "macos", target_os = "windows"))]
#[ignore = "host desktop: draws the agent-cursor overlay window on the real display; see libs/cua-driver/tests/manual-e2e-allowlist.txt"]
fn overlay_hover_stays_alive() {
    //! Verify that calling hover with the overlay enabled does not crash the process.
    //! The overlay renders to a transparent NSWindow on the main thread; the MCP server
    //! sends commands via the global channel.  Any crash in the render thread (e.g. wrong
    //! GCD queue pointer, bad CGImage argument types) would cause this test to fail with
    //! an early EOF or a non-zero exit code.
    let Some(mut d) = spawn_with_overlay() else {
        return;
    };

    // Call hover several times to drive the overlay render loop.
    for (x, y) in [(100.0_f64, 200.0_f64), (400.0, 300.0), (800.0, 600.0)] {
        let resp = d.call_raw("hover", serde_json::json!({"x": x, "y": y }));
        // Should succeed (isError absent or false).
        let is_error = resp["result"]["isError"].as_bool().unwrap_or(false);
        assert!(!is_error, "hover failed: {:?}", resp);
    }

    // Also call get_agent_cursor_state — should report the last position.
    let resp = d.call_raw("get_agent_cursor_state", serde_json::json!({}));
    assert!(!resp["result"]["isError"].as_bool().unwrap_or(false));

    // Give the render loop a chance to tick (two frames ≈ 33 ms).
    std::thread::sleep(std::time::Duration::from_millis(100));

    // Process must still be alive: probe with one more request.
    let resp = d.call_raw("get_agent_cursor_state", serde_json::json!({}));
    assert!(
        resp["error"].is_null(),
        "cua-driver crashed during overlay hover test"
    );
}

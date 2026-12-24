// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Image / capture / recording tool tests.
//!
//! The recording session
//! lifecycle (start/stop + action.json), recording screenshot capture,
//! click `debug_image_out`, and the `set_config`
//! screenshot-resize pipeline. Split out of the old monolithic
//! `mcp_protocol_test.rs`; mac/windows pairs merge and branch only where
//! assertions differ.
//!
//! Tests that dispatch a real click into whichever window is on screen are
//! `#[ignore]`d so a plain `cargo test` never sends input. Run them with
//! `--ignored` only on a disposable desktop.

#![cfg(any(target_os = "macos", target_os = "windows"))]

use cua_driver_testkit::RawDriver;

fn spawn_unrestricted() -> Option<RawDriver> {
    RawDriver::spawn_with_env(&[
        ("CUA_DRIVER_PERMISSION_MODE", "unrestricted"),
        ("CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS", "1"),
    ])
}

#[test]
#[cfg(any(target_os = "macos", target_os = "windows"))]
#[ignore = "host desktop: captures the whole display with screencapture (Screen Recording); see libs/cua-driver/tests/manual-e2e-allowlist.txt"]
fn recording_session() {
    //! Enable recording, invoke a non-read-only tool (recorded), disable, verify action.json written.
    let Some(mut d) = spawn_unrestricted() else {
        return;
    };

    let tmp_dir =
        std::env::temp_dir().join(format!("cua-driver-rs-rec-test-{}", std::process::id()));
    let tmp_str = tmp_dir.to_string_lossy().to_string();

    d.send(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    d.recv();

    // Enable recording.
    d.send(&serde_json::json!({
        "jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"start_recording","arguments":{"output_dir":tmp_str,"record_video":false}}
    }));
    let resp = d.recv();
    assert!(
        !resp["result"]["isError"].as_bool().unwrap_or(false),
        "start_recording failed: {resp:?}"
    );
    assert!(resp["result"]["structuredContent"]["enabled"]
        .as_bool()
        .unwrap_or(false));

    // Invoke a non-read-only tool — should be recorded.
    if cfg!(target_os = "windows") {
        d.send(&serde_json::json!({
            "jsonrpc":"2.0","id":3,"method":"tools/call",
            "params":{"name":"click","arguments":{"button":"none","x":100.0,"y":200.0}}
        }));
    } else {
        d.send(&serde_json::json!({
            "jsonrpc":"2.0","id":3,"method":"tools/call",
            "params":{"name":"set_agent_cursor","arguments":{"session":"default","enabled":false}}
        }));
    }
    d.recv();

    // get_recording_state — next_turn should advance after one recorded action.
    d.send(&serde_json::json!({
        "jsonrpc":"2.0","id":4,"method":"tools/call",
        "params":{"name":"get_recording_state","arguments":{}}
    }));
    let resp = d.recv();
    let next_turn = resp["result"]["structuredContent"]["next_turn"]
        .as_u64()
        .unwrap_or(0);
    assert!(next_turn >= 2, "expected next_turn >= 2, got {next_turn}");

    // Disable recording.
    d.send(&serde_json::json!({
        "jsonrpc":"2.0","id":5,"method":"tools/call",
        "params":{"name":"stop_recording","arguments":{}}
    }));
    let resp = d.recv();
    assert!(!resp["result"]["structuredContent"]["enabled"]
        .as_bool()
        .unwrap_or(true));
    drop(d);

    // Small sync wait for the write to flush.
    std::thread::sleep(std::time::Duration::from_millis(50));

    // Verify turn-00001/action.json was written.
    let action_path = tmp_dir.join("turn-00001").join("action.json");
    assert!(action_path.exists(), "Expected {action_path:?} to exist");
    let content: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&action_path).unwrap()).unwrap();
    if cfg!(target_os = "windows") {
        assert_eq!(content["tool"].as_str().unwrap_or(""), "click");
        assert_eq!(content["arguments"]["x"].as_f64().unwrap_or(0.0), 100.0);
    } else {
        assert_eq!(content["tool"].as_str().unwrap_or(""), "set_agent_cursor");
        assert_eq!(content["arguments"]["enabled"].as_bool(), Some(false));
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
#[cfg(target_os = "macos")]
#[ignore = "sends real input to a live desktop window; run with --ignored only on a disposable desktop"]
fn recording_screenshot_capture() {
    //! When recording is active and a tool call includes a window_id, a screenshot.png
    //! should appear alongside action.json in the turn folder.
    let Some(mut d) = RawDriver::spawn() else {
        return;
    };

    let tmp_dir = std::env::temp_dir().join(format!("cua-driver-rs-rec-ss-{}", std::process::id()));
    let tmp_str = tmp_dir.to_string_lossy().to_string();

    d.send(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    d.recv();

    // Find a capturable on-screen window.
    d.send(&serde_json::json!({
        "jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"list_windows","arguments":{"on_screen_only":true}}
    }));
    let resp = d.recv();
    let wins = resp["result"]["structuredContent"]["windows"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    // Prefer windows with non-empty titles (more likely capturable).
    let win = wins
        .iter()
        .find(|w| w["pid"].as_i64().is_some() && !w["title"].as_str().unwrap_or("").is_empty())
        .or_else(|| wins.iter().find(|w| w["pid"].as_i64().is_some()));
    let Some(win) = win else {
        eprintln!("No on-screen windows — skipping recording screenshot test");
        return;
    };
    let window_id = win["window_id"].as_u64().unwrap();
    let pid = win["pid"].as_i64().unwrap();

    // Enable recording.
    d.send(&serde_json::json!({
        "jsonrpc":"2.0","id":3,"method":"tools/call",
        "params":{"name":"start_recording","arguments":{"output_dir":tmp_str,"record_video":false}}
    }));
    let resp = d.recv();
    assert!(
        !resp["result"]["isError"].as_bool().unwrap_or(false),
        "start_recording failed: {resp:?}"
    );

    // Invoke click (non-read-only) with window_id + pid — recording should capture screenshot.
    d.send(&serde_json::json!({
        "jsonrpc":"2.0","id":4,"method":"tools/call",
        "params":{"name":"click","arguments":{"pid": pid, "window_id": window_id, "x":0.0,"y":0.0}}
    }));
    d.recv(); // result may be error if coords are off-window — that's ok

    // Disable recording.
    d.send(&serde_json::json!({
        "jsonrpc":"2.0","id":5,"method":"tools/call",
        "params":{"name":"stop_recording","arguments":{}}
    }));
    d.recv();
    drop(d);

    std::thread::sleep(std::time::Duration::from_millis(100));

    // action.json must exist.
    let turn_dir = tmp_dir.join("turn-00001");
    let action_path = turn_dir.join("action.json");
    assert!(
        action_path.exists(),
        "Expected action.json at {action_path:?}"
    );
    let content: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&action_path).unwrap()).unwrap();
    assert_eq!(content["tool"].as_str().unwrap_or(""), "click");

    // screenshot.png should exist if screencapture succeeded for this window.
    let ss_path = turn_dir.join("screenshot.png");
    if !ss_path.exists() {
        eprintln!("screenshot.png not written for window {window_id} (may be uncapturable) — skipping PNG check");
    } else {
        let ss_bytes = std::fs::read(&ss_path).unwrap();
        assert!(!ss_bytes.is_empty(), "screenshot.png should not be empty");
        assert_eq!(
            &ss_bytes[..4],
            b"\x89PNG",
            "screenshot.png should be a valid PNG"
        );

        // click.png should also exist (click at 0,0 with crosshair marker).
        let click_path = turn_dir.join("click.png");
        if !click_path.exists() {
            eprintln!("click.png not written — skipping click PNG check");
        } else {
            let click_bytes = std::fs::read(&click_path).unwrap();
            assert!(!click_bytes.is_empty(), "click.png should not be empty");
            assert_eq!(
                &click_bytes[..4],
                b"\x89PNG",
                "click.png should be a valid PNG"
            );
        }
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
#[cfg(target_os = "macos")]
#[ignore = "sends real input to a live desktop window; run with --ignored only on a disposable desktop"]
fn click_debug_image_out() {
    //! click with debug_image_out writes a PNG crosshair file and then proceeds.
    //! Verifies the debug capture path works end-to-end.
    let Some(mut d) = RawDriver::spawn() else {
        return;
    };

    d.send(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    d.recv();

    d.send(&serde_json::json!({
        "jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"list_windows","arguments":{"on_screen_only": true}}
    }));
    let resp = d.recv();
    let wins = resp["result"]["structuredContent"]["windows"].as_array();
    // Prefer a window with a non-empty title to avoid uncapturable overlay/system windows.
    let Some(win) = wins.and_then(|a| {
        a.iter()
            .find(|w| w["pid"].as_i64().is_some() && !w["title"].as_str().unwrap_or("").is_empty())
            .or_else(|| a.iter().find(|w| w["pid"].as_i64().is_some()))
    }) else {
        eprintln!("No on-screen windows — skipping debug_image_out test");
        return;
    };
    let pid = win["pid"].as_i64().unwrap();
    let wid = win["window_id"].as_u64().unwrap();

    let dbg_path =
        std::env::temp_dir().join(format!("cua-driver-rs-dbg-{}.png", std::process::id()));
    let dbg_path_str = dbg_path.to_string_lossy().to_string();

    // Click with debug_image_out — should write the PNG and then proceed.
    d.send(&serde_json::json!({
        "jsonrpc":"2.0","id":3,"method":"tools/call",
        "params":{"name":"click","arguments":{
            "pid": pid, "window_id": wid,
            "x": 10.0, "y": 10.0,
            "debug_image_out": dbg_path_str
        }}
    }));
    let resp = d.recv();
    assert!(
        resp["error"].is_null(),
        "Protocol error from click+debug_image_out: {resp:?}"
    );

    // The tool may return isError if screencapture can't capture this particular window
    // (e.g., overlay windows, system windows). If that happens, skip the PNG check.
    let is_error = resp["result"]["isError"].as_bool().unwrap_or(false);
    if is_error {
        let msg = resp["result"]["content"][0]["text"].as_str().unwrap_or("?");
        eprintln!("debug_image_out screenshot failed for this window ({msg}) — skipping PNG check");
        return;
    }

    // Verify the PNG was actually written.
    assert!(
        dbg_path.exists(),
        "debug_image_out PNG was not written to {dbg_path:?}"
    );
    let meta = std::fs::metadata(&dbg_path).expect("metadata");
    assert!(
        meta.len() > 100,
        "debug_image_out PNG is suspiciously small"
    );

    let _ = std::fs::remove_file(&dbg_path);
}

#[test]
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn set_config_screenshot_resize() {
    //! set_config(max_image_dimension=200) then get_window_state — the returned
    //! window image must have both dimensions ≤ 200.
    let Some(mut d) = spawn_unrestricted() else {
        return;
    };

    d.send(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    d.recv();

    // Set a tiny max_image_dimension so the window screenshot will be resized.
    d.send(&serde_json::json!({
        "jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"set_config","arguments":{"max_image_dimension":200}}
    }));
    let resp = d.recv();
    assert!(resp["error"].is_null(), "set_config failed: {resp:?}");
    assert!(
        !resp["result"]["isError"].as_bool().unwrap_or(false),
        "set_config returned error: {resp:?}"
    );

    // Find a visible window to capture through the canonical state tool.
    d.send(&serde_json::json!({
        "jsonrpc":"2.0","id":3,"method":"tools/call",
        "params":{"name":"list_windows","arguments":{}}
    }));
    let listed = d.recv();
    let windows = listed["result"]["structuredContent"]["windows"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut tried = 0usize;
    let mut capture_errors = Vec::new();
    let mut captured = false;
    for target in windows
        .iter()
        .filter(|window| window["is_on_screen"].as_bool() == Some(true))
        .take(5)
    {
        let (Some(pid), Some(window_id)) = (target["pid"].as_u64(), target["window_id"].as_u64())
        else {
            continue;
        };
        tried += 1;
        d.send(&serde_json::json!({
            "jsonrpc":"2.0","id":3 + tried as u64,"method":"tools/call",
            "params":{"name":"get_window_state","arguments":{
                "pid":pid,"window_id":window_id,"max_elements":10,"max_depth":2
            }}
        }));
        let state = d.recv();
        let structured = &state["result"]["structuredContent"];
        match (
            structured["screenshot_width"].as_u64(),
            structured["screenshot_height"].as_u64(),
        ) {
            (Some(w), Some(h)) => {
                assert!(
                    !state["result"]["isError"].as_bool().unwrap_or(false),
                    "get_window_state returned image dimensions with an error: {state:?}"
                );
                assert!(
                    w > 0 && w <= 200,
                    "screenshot width {w} should be in 1..=200"
                );
                assert!(
                    h > 0 && h <= 200,
                    "screenshot height {h} should be in 1..=200"
                );
                captured = true;
                break;
            }
            _ => {
                // macOS reports an object, Windows a string; either means the
                // window was not capturable from this session.
                let error = match &structured["screenshot_error"] {
                    serde_json::Value::Null => None,
                    serde_json::Value::String(text) => Some(text.clone()),
                    other => Some(other.to_string()),
                };
                capture_errors.push((window_id, error));
            }
        }
    }

    let describe = |errors: &[(u64, Option<String>)]| {
        errors
            .iter()
            .map(|(id, error)| {
                format!(
                    "window_id={id}: {}",
                    error
                        .as_deref()
                        .unwrap_or("no dimensions and no screenshot_error")
                )
            })
            .collect::<Vec<_>>()
            .join(" | ")
    };
    if tried == 0 {
        eprintln!("No on-screen windows found — skipping resize assertion");
    } else if !captured && capture_errors.iter().all(|(_, error)| error.is_some()) {
        // Capture is unavailable in this session (no Screen Recording grant,
        // Windows Session 0): there is nothing to resize.
        eprintln!(
            "No visible window was capturable — skipping resize assertion. Errors: {}",
            describe(&capture_errors)
        );
    } else {
        assert!(
            captured,
            "Expected a capturable window with resized image dimensions. Errors: {}",
            describe(&capture_errors)
        );
    }

    // get_config should reflect the updated value even in a headless session.
    d.send(&serde_json::json!({
        "jsonrpc":"2.0","id":100,"method":"tools/call",
        "params":{"name":"get_config","arguments":{}}
    }));
    let resp = d.recv();
    let dim = resp["result"]["structuredContent"]["max_image_dimension"].as_u64();
    assert_eq!(
        dim,
        Some(200),
        "get_config should reflect max_image_dimension=200"
    );
}

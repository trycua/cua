// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Parity check for `press_key`.

#[cfg(windows)]
pub mod support;

#[cfg(windows)]
fn main() {
    use serde_json::json;
    let mut client = support::Client::connect(4);

    // 1. Missing key error.
    let v1 = client.call("press_key", json!({"pid":1}));
    let err1 = support::text(&v1);
    assert!(
        err1.contains("Missing required string field: key"),
        "Expected Swift-style key error, got: {err1:?}"
    );
    println!("Missing-key err OK: {err1:?}");

    // 2. A stale element_token without window_id is refused.
    let v2 = client.call(
        "press_key",
        json!({"pid":1,"key":"a","element_token":"s00000000:0"}),
    );
    let err2 = support::text(&v2);
    assert!(
        err2.contains("element_token is stale"),
        "Expected Swift-style element-without-window error, got: {err2:?}"
    );
    println!("Element-without-window err OK");

    // 3. Press a key against a real window.
    let (pid, wid) = client.window(&["chrome.exe", "notepad.exe"]);
    // Press End key (safe — scrolls to bottom of page; doesn't modify content).
    let v3 = client.call("press_key", json!({"pid":pid,"window_id":wid,"key":"end"}));
    let text3 = support::text(&v3);
    println!("Press resp: {text3:?}");
    assert!(
        text3.contains("pressed end") && text3.contains(&format!("of pid {pid}")),
        "Press text format wrong: {text3:?}"
    );

    println!("\n✅ PASS: press_key error wording + text format verified");
}

#[cfg(not(target_os = "windows"))]
fn main() {}

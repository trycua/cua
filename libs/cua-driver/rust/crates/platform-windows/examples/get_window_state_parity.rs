// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Parity check for `get_window_state` error wording + validation guards.

#[cfg(windows)]
pub mod support;

#[cfg(windows)]
fn main() {
    use serde_json::json;
    let mut client = support::Client::connect(6);

    // 1. Missing pid.
    let r1 = client.call("get_window_state", json!({}));
    let e1 = support::text(&r1);
    assert!(
        e1.to_lowercase().contains("pid") && e1.to_lowercase().contains("required"),
        "Missing-pid wording wrong: {e1:?}"
    );
    println!("Missing-pid err OK");

    // 2. Missing window_id (with valid pid).
    let wins = client.windows();
    let (pid, wid) = support::ids(support::find(&wins, &["chrome"]).expect("no chrome"));

    let r2 = client.call("get_window_state", json!({"pid":pid}));
    let e2 = support::text(&r2);
    assert!(
        e2.to_lowercase().contains("window_id") && e2.to_lowercase().contains("required"),
        "Missing-window_id wording wrong: {e2:?}"
    );
    println!("Missing-window_id err OK");

    // 3. Mismatched pid + window_id (pick another window's pid).
    let other = wins.iter().find(|w| {
        let p = w.pointer("/pid").and_then(|n| n.as_u64()).unwrap_or(0);
        p != pid
    });
    if let Some(other) = other {
        let other_pid = other.pointer("/pid").and_then(|n| n.as_u64()).unwrap();
        let r3 = client.call("get_window_state", json!({"pid":other_pid,"window_id":wid}));
        let e3 = support::text(&r3);
        assert!(
            e3.contains("belongs to pid") || e3.contains("has no window_id"),
            "Mismatched-pid wording wrong: {e3:?}"
        );
        println!("Mismatched-pid err OK");
    }

    // 4. Bogus window_id.
    let r4 = client.call("get_window_state", json!({"pid":pid,"window_id":99999999}));
    let e4 = support::text(&r4);
    assert!(
        e4.contains("has no window_id"),
        "Bogus-window_id wording wrong: {e4:?}"
    );
    println!("Bogus-window_id err OK");

    println!("\n✅ PASS: get_window_state error wording + validation guards verified");
}

#[cfg(not(target_os = "windows"))]
fn main() {}

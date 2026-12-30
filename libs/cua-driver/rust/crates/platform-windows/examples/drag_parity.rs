// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Parity check for `drag` error wording + text format.

#[cfg(windows)]
pub mod support;

#[cfg(windows)]
fn main() {
    use serde_json::json;
    let mut client = support::Client::connect(6);

    let (pid, wid) = client.window(&["chrome"]);

    // 1. Missing coordinates.
    let r1 = client.call("drag", json!({"pid":pid,"window_id":wid,"from_x":10}));
    let e1 = support::text(&r1);
    assert!(
        e1.contains("from_x/from_y/to_x/to_y are all required"),
        "Missing-coords wording wrong: {e1:?}"
    );
    println!("Missing-coords err OK");

    // A three-point path still reports the two endpoints. Bind to the
    // capture made on this pipe so a peer cannot change the scale.
    let capture_id = client.native_capture(pid, wid);
    let r2 = client.call(
        "drag",
        json!({
            "pid":pid,"window_id":wid,"capture_id":capture_id,
            "path":[[100,100],[102,100],[102,102]],"duration_ms":50,"steps":2
        }),
    );
    let t2 = support::text(&r2);
    println!("Drag resp: {t2:?}");
    assert!(
        t2.contains("dragged to (102, 102) at (100, 100)")
            && t2.contains("[screen (")
            && t2.contains(&format!("of pid {pid}")),
        "Drag text format wrong: {t2:?}"
    );

    println!("\n✅ PASS: drag error wording + text format verified");
}

#[cfg(not(target_os = "windows"))]
fn main() {}

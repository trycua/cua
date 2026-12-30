// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Parity check for `type_text`.

#[cfg(windows)]
pub mod support;

#[cfg(windows)]
fn main() {
    use serde_json::json;
    let mut client = support::Client::connect(4);

    // 1. Missing text error.
    let r1 = client.call("type_text", json!({"pid":1}));
    let e1 = support::text(&r1);
    assert!(
        e1.contains("text") && e1.to_lowercase().contains("required"),
        "Missing-text wording wrong: {e1:?}"
    );
    println!("Missing-text err OK");

    // 2. A stale element_token without window_id.
    let r2 = client.call(
        "type_text",
        json!({"pid":1,"text":"x","element_token":"s00000000:0"}),
    );
    let e2 = support::text(&r2);
    assert!(
        e2.contains("element_token is stale"),
        "Element-without-window wording wrong: {e2:?}"
    );
    println!("Element-without-window err OK");

    // 3. Real type against Chrome address bar — we can't reliably target it
    // here; just send to Chrome's window and verify the response text format.
    let (pid, wid) = client.window(&["chrome", "notepad"]);
    let r3 = client.call(
        "type_text",
        json!({"pid":pid,"window_id":wid,"text":"hello","delay_ms":10}),
    );
    let t3 = support::text(&r3);
    println!("Type resp: {t3:?}");
    assert!(
        t3.contains("typed 5 character(s)") && t3.contains(&format!("of pid {pid}")),
        "Type text format wrong: {t3:?}"
    );

    println!("\n✅ PASS: type_text validation + text format verified");
}

#[cfg(not(target_os = "windows"))]
fn main() {}

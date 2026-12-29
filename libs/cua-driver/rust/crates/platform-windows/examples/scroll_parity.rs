// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Parity check for `scroll`.

#[cfg(windows)]
pub mod support;

#[cfg(windows)]
fn main() {
    use serde_json::json;
    let mut client = support::Client::connect(4);

    // Missing direction error.
    let r1 = client.call("scroll", json!({"pid":1}));
    let e1 = support::text(&r1);
    assert!(
        e1.contains("direction") && e1.to_lowercase().contains("required"),
        "Missing-direction error should mention direction + required: {e1:?}"
    );
    println!("Missing-direction err OK");

    // A stale element_token without window_id.
    let r2 = client.call(
        "scroll",
        json!({"pid":1,"direction":"down","element_token":"s00000000:0"}),
    );
    let e2 = support::text(&r2);
    assert!(
        e2.contains("element_token is stale"),
        "Element-without-window wording wrong: {e2:?}"
    );
    println!("Element-without-window err OK");

    // Real scroll against Chrome.
    let (pid, wid) = client.window(&["chrome", "notepad"]);
    let r3 = client.call(
        "scroll",
        json!({"pid":pid,"window_id":wid,"direction":"down","by":"page","amount":2}),
    );
    let t3 = support::text(&r3);
    println!("Scroll resp: {t3:?}");
    assert!(
        t3.contains("scrolled down by 2 page(s)") && t3.contains(&format!("of pid {pid}")),
        "Scroll text format wrong: {t3:?}"
    );

    println!("\n✅ PASS: scroll validation + text format verified");
}

#[cfg(not(target_os = "windows"))]
fn main() {}

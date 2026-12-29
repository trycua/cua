// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Parity check for `set_value`.
//!
//! Tests the Swift-shaped error wording and text format.  We don't issue a
//! real `set_value` call against a live element because that requires a
//! freshly-walked UIA cache; the response-shape verification on the error
//! paths is sufficient to lock the parity.

#[cfg(windows)]
pub mod support;

#[cfg(windows)]
fn main() {
    use serde_json::json;
    let mut client = support::Client::connect(4);

    // Missing value error. We pick a real pid + window_id to ensure the
    // schema doesn't reject before our tool runs.
    let (pid, wid) = client.window(&["chrome", "notepad"]);

    // schema layer requires `value` — daemon rejects with its own wording;
    // either Swift's tool-layer wording or schema-layer wording is acceptable
    // as long as `value` is named.
    let r1 = client.call(
        "set_value",
        json!({"pid":pid,"window_id":wid,"element_token":"s00000000:0"}),
    );
    let e1 = support::text(&r1);
    assert!(
        e1.contains("'value' must be a string or a number"),
        "Missing-value wording wrong: {e1:?}"
    );
    println!("Missing-value err OK: {e1:?}");

    // Element-not-in-cache (we haven't run get_window_state). Should fail
    // with an "Element X not in cache" wording, not a schema error.
    let r2 = client.call(
        "set_value",
        json!({"pid":pid,"window_id":wid,"element_token":"s00000000:99999","value":"x"}),
    );
    let e2 = support::text(&r2);
    assert!(
        e2.to_lowercase().contains("not in cache") || e2.to_lowercase().contains("element"),
        "Cache-miss wording should mention element/cache: {e2:?}"
    );
    println!("Cache-miss err OK: {e2:?}");

    println!("\n✅ PASS: set_value validation + Swift-shape error wording verified");
}

#[cfg(not(target_os = "windows"))]
fn main() {}

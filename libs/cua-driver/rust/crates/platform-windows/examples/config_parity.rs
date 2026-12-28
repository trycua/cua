// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Parity check for `get_config` + `set_config`.

#[cfg(windows)]
pub mod support;

#[cfg(windows)]
fn main() {
    use serde_json::json;
    let mut client = support::Client::connect(4);

    // 1. get_config — text starts with "✅ " followed by pretty JSON.
    let v1 = client.call("get_config", json!({}));
    let t1 = support::text(&v1);
    assert!(
        t1.starts_with("✅ "),
        "get_config text should start with '✅ ': {t1:?}"
    );
    // Pretty JSON should contain schema_version and max_image_dimension keys.
    assert!(
        t1.contains("\"schema_version\"") && t1.contains("\"max_image_dimension\""),
        "get_config JSON missing keys: {t1:?}"
    );
    // structuredContent should have the same fields.
    let sc1 = v1.pointer("/result/structuredContent").unwrap();
    assert!(sc1.get("schema_version").is_some());
    assert!(sc1.get("max_image_dimension").is_some());
    println!("get_config OK");

    // 2. Set a single key.
    let v2 = client.call(
        "set_config",
        json!({"key":"max_image_dimension","value":800}),
    );
    assert_eq!(
        v2.pointer("/result/structuredContent/max_image_dimension"),
        Some(&serde_json::json!(800))
    );
    println!("set_config single key OK");

    // 3. Set a field directly.
    let v3 = client.call("set_config", json!({"max_image_dimension":1024}));
    let md3 = v3
        .pointer("/result/structuredContent/max_image_dimension")
        .and_then(|n| n.as_u64());
    assert_eq!(md3, Some(1024));
    println!("set_config max_image_dimension=1024 OK");

    // 4. set_config unknown key error.
    let r4 = client.call("set_config", json!({"key":"bogus","value":42}));
    let e4 = support::text(&r4);
    assert!(
        e4.contains("Unknown config key"),
        "Unknown-key wording wrong: {e4:?}"
    );
    println!("set_config unknown-key err OK");

    // 5. set_config missing inputs error.
    let r5 = client.call("set_config", json!({}));
    let e5 = support::text(&r5);
    assert!(
        e5.to_lowercase().contains("required") || e5.to_lowercase().contains("missing"),
        "Missing-input wording should mention required/missing: {e5:?}"
    );
    println!("set_config missing-input err OK");

    // Restore defaults.
    let _ = client.call("set_config", json!({"max_image_dimension":0}));

    println!("\n✅ PASS: get_config + set_config verified");
}

#[cfg(not(target_os = "windows"))]
fn main() {}

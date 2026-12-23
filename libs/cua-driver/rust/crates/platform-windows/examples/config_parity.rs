// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Parity check for `get_config` + `set_config`.

#[cfg(target_os = "windows")]
use std::io::{Read, Write};
#[cfg(target_os = "windows")]
use std::time::{Duration, Instant};

#[cfg(target_os = "windows")]
fn main() {
    let mut pipe = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(r"\\.\pipe\cua-driver")
        .expect("open pipe");

    fn req(p: &mut std::fs::File, json: &str) -> String {
        p.write_all(format!("{json}\n").as_bytes()).unwrap();
        p.flush().ok();
        let mut out = Vec::new();
        let mut buf: Vec<u8> = vec![0u8; 64 * 1024];
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            if Instant::now() > deadline {
                panic!("timeout");
            }
            let n = p.read(&mut buf).unwrap_or(0);
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
            if out.contains(&b'\n') {
                break;
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }
    fn extract_text(v: &serde_json::Value) -> String {
        v.pointer("/result/content/0/text")
            .and_then(|t| t.as_str())
            .or_else(|| v.pointer("/error").and_then(|e| e.as_str()))
            .map(|s| s.to_owned())
            .unwrap_or_default()
    }

    // 1. get_config — text starts with "✅ " followed by pretty JSON.
    let r1 = req(
        &mut pipe,
        r#"{"method":"call","name":"get_config","args":{}}"#,
    );
    let v1: serde_json::Value = serde_json::from_str(r1.trim()).unwrap();
    let t1 = extract_text(&v1);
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
    let r2 = req(
        &mut pipe,
        r#"{"method":"call","name":"set_config","args":{"key":"max_image_dimension","value":800}}"#,
    );
    let v2: serde_json::Value = serde_json::from_str(r2.trim()).unwrap();
    assert_eq!(
        v2.pointer("/result/structuredContent/max_image_dimension"),
        Some(&serde_json::json!(800))
    );
    println!("set_config single key OK");

    // 3. Set a field directly.
    let r3 = req(
        &mut pipe,
        r#"{"method":"call","name":"set_config","args":{"max_image_dimension":1024}}"#,
    );
    let v3: serde_json::Value = serde_json::from_str(r3.trim()).unwrap();
    let md3 = v3
        .pointer("/result/structuredContent/max_image_dimension")
        .and_then(|n| n.as_u64());
    assert_eq!(md3, Some(1024));
    println!("set_config max_image_dimension=1024 OK");

    // 4. set_config unknown key error.
    let r4 = req(
        &mut pipe,
        r#"{"method":"call","name":"set_config","args":{"key":"bogus","value":42}}"#,
    );
    let e4 = extract_text(&serde_json::from_str(r4.trim()).unwrap());
    assert!(
        e4.contains("Unknown config key"),
        "Unknown-key wording wrong: {e4:?}"
    );
    println!("set_config unknown-key err OK");

    // 5. set_config missing inputs error.
    let r5 = req(
        &mut pipe,
        r#"{"method":"call","name":"set_config","args":{}}"#,
    );
    let e5 = extract_text(&serde_json::from_str(r5.trim()).unwrap());
    assert!(
        e5.to_lowercase().contains("required") || e5.to_lowercase().contains("missing"),
        "Missing-input wording should mention required/missing: {e5:?}"
    );
    println!("set_config missing-input err OK");

    // Restore defaults.
    let _ = req(
        &mut pipe,
        r#"{"method":"call","name":"set_config","args":{"max_image_dimension":0}}"#,
    );

    println!("\n✅ PASS: get_config + set_config verified");
}

#[cfg(not(target_os = "windows"))]
fn main() {}

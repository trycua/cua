// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Exercise a session cursor update and its validation errors.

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

    let empty = req(
        &mut pipe,
        r#"{"method":"call","name":"set_agent_cursor","args":{"session":"parity"}}"#,
    );
    let response: serde_json::Value = serde_json::from_str(&empty).unwrap();
    assert_eq!(response["result"]["isError"], true);

    // Update visibility and badge together on one session.
    let updated = req(
        &mut pipe,
        r#"{"method":"call","name":"set_agent_cursor","args":{"session":"parity","enabled":true,"badge":{"show_session_label":false}}}"#,
    );
    let updated: serde_json::Value = serde_json::from_str(updated.trim()).unwrap();
    println!("Update resp: {:?}", extract_text(&updated));
    let state = &updated["result"]["structuredContent"];
    assert_eq!(state["enabled"], true);
    assert_eq!(state["badge"]["show_session_label"], false);

    // An unknown setting is a tool error.
    let unknown = req(
        &mut pipe,
        r#"{"method":"call","name":"set_agent_cursor","args":{"session":"parity","motion":{}}}"#,
    );
    let error = extract_text(&serde_json::from_str(unknown.trim()).unwrap());
    assert!(
        error.contains("motion"),
        "Unknown-setting error wrong: {error:?}"
    );

    println!("\n✅ PASS: set_agent_cursor");
}

#[cfg(not(target_os = "windows"))]
fn main() {}

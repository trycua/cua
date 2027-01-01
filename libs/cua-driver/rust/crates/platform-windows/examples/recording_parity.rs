// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Smoke check for the recording tools via the Windows named-pipe daemon.
//!
//! Renamed from the old "Swift-parity" check — the API split into
//! `start_recording` + `stop_recording` (see JOURNAL_VIDEO.md) means
//! the older Swift CLI surface is no longer the reference. This file
//! verifies the new contract end-to-end against a running daemon.

#[cfg(windows)]
pub mod support;

#[cfg(windows)]
fn main() {
    use serde_json::json;
    let mut client = support::Client::connect(4);

    // 1. Stop to start clean (idempotent).
    let _ = client.call("stop_recording", json!({}));

    // 2. get_recording_state — disabled.
    let r1 = client.call("get_recording_state", json!({}));
    let t1 = support::text(&r1);
    assert_eq!(t1, "✅ recording: disabled", "Disabled text wrong: {t1:?}");
    println!("get_recording_state disabled OK");

    // 3. start_recording without output_dir → must error.
    let r2 = client.call("start_recording", json!({}));
    let e2 = support::text(&r2);
    assert!(
        e2.to_lowercase().contains("output_dir") && e2.to_lowercase().contains("required"),
        "Missing-output_dir wording wrong: {e2:?}"
    );
    println!("Missing-output_dir err OK");

    // 4. Start with output_dir, opt out of video (no ffmpeg dependency).
    let dir = std::env::temp_dir().join("cua-rec-parity");
    let r4 = client.call(
        "start_recording",
        json!({"output_dir":dir,"record_video":false}),
    );
    let t4 = support::text(&r4);
    println!("Start resp: {t4:?}");
    assert!(
        t4.starts_with("✅ Recording started -> "),
        "Start text wrong: {t4:?}"
    );

    // 5. get_recording_state — enabled.
    let r5 = client.call("get_recording_state", json!({}));
    let t5 = support::text(&r5);
    println!("State enabled: {t5:?}");
    assert!(
        t5.starts_with("✅ recording: enabled output_dir=") && t5.contains("next_turn="),
        "Enabled state text wrong: {t5:?}"
    );

    // 6. Stop.
    let r6 = client.call("stop_recording", json!({}));
    let t6 = support::text(&r6);
    assert!(
        t6.starts_with("✅ Recording stopped."),
        "Stop text wrong: {t6:?}"
    );

    println!("\n✅ PASS: start_recording + stop_recording + get_recording_state");
}

#[cfg(not(target_os = "windows"))]
fn main() {}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Parity check for `click` tool text format.
//!
//! Drives the daemon and asserts:
//! - A missing target is refused with the reason.
//! - Pixel clicks say what was done, where, and in which mode.
//!
//! Hard 4-second timeout per call.

#[cfg(windows)]
pub mod support;

#[cfg(windows)]
fn main() {
    use serde_json::json;
    let mut client = support::Client::connect(4);

    let wins = client.windows();
    let preferred = ["chrome.exe", "msedge.exe", "firefox.exe", "notepad.exe"];
    let target = support::find(&wins, &preferred)
        .or_else(|| {
            wins.iter().find(|w| {
                let name = w
                    .pointer("/app_name")
                    .and_then(|s| s.as_str())
                    .unwrap_or("");
                !name.contains("cua-driver")
                    && !name.contains("parsecd")
                    && !name.contains("examples")
                    && !name.contains("dwm")
            })
        })
        .expect("no suitable target window");
    let (pid, wid) = support::ids(target);
    println!(
        "Clicking pid={pid} window_id={wid} app={}",
        target
            .pointer("/app_name")
            .and_then(|s| s.as_str())
            .unwrap_or("?")
    );

    // 1. Missing-target wording (now that we have a real pid + window_id).
    let v_m = client.call("click", json!({"pid":pid,"window_id":wid}));
    let err1 = support::text(&v_m);
    assert!(
        err1.contains("no element_token and no x/y were given"),
        "Expected the missing-target wording, got: {err1:?}"
    );
    println!("Missing-target err OK: {err1:?}");

    // The following two clicks use pixels in this session's native window image.
    let capture_id = client.native_capture(pid, wid);
    let v2 = client.call(
        "click",
        json!({"pid":pid,"window_id":wid,"capture_id":capture_id,"x":100,"y":100}),
    );
    let text2 = support::text(&v2);
    println!("Pixel-click resp: {text2:?}");
    assert!(
        text2.contains("clicked at (100, 100)") && text2.contains(&format!("of pid {pid}")),
        "Click text format wrong: {text2:?}"
    );

    // 3. A double-click is called one.
    let v3 = client.call(
        "click",
        json!({"pid":pid,"window_id":wid,"x":100,"y":100,"count":2}),
    );
    let text3 = support::text(&v3);
    println!("Double-click resp: {text3:?}");
    assert!(
        text3.contains("double-clicked at (100, 100)"),
        "Double-click text format wrong: {text3:?}"
    );

    println!("\n✅ PASS: click error wording + click/double-click text format verified");
}

#[cfg(not(target_os = "windows"))]
fn main() {}

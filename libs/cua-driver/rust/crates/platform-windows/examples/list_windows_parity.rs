// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Parity check for `list_windows`.

#[cfg(windows)]
pub mod support;

#[cfg(windows)]
fn main() {
    use serde_json::json;
    let mut client = support::Client::connect(4);

    let v = client.call("list_windows", json!({}));
    let text = v
        .pointer("/result/content/0/text")
        .and_then(|t| t.as_str())
        .expect("missing text");
    let header = text.lines().next().unwrap_or("");
    println!("Header: {header:?}");
    assert!(
        header.starts_with("✅ Found ") && header.contains(" window(s) across "),
        "Header does not match Swift format: {header:?}"
    );
    assert!(
        header.contains("SkyLight Space SPIs unavailable"),
        "Windows should append the SPI-unavailable note (matches Swift's else branch)"
    );

    let wins = v
        .pointer("/result/structuredContent/windows")
        .and_then(|w| w.as_array())
        .expect("structuredContent.windows is not an array");

    // Window enumeration requires an attached interactive desktop. In
    // Session 0 (services / SSH-launched processes) `EnumWindows` is
    // scoped to the caller's window station which has no on-screen
    // windows, so an empty array here is correct behavior — not a
    // regression. Skip the "non-empty" assertion in that case.
    let in_session_0 = matches!(platform_windows::diagnostics::current_session_id(), Some(0),);
    if in_session_0 {
        println!(
            "(Session 0: skipping non-empty-windows assertion — no interactive desktop attached)"
        );
    } else {
        assert!(!wins.is_empty(), "expected at least one visible window");
    }

    for w in wins {
        for key in &[
            "window_id",
            "pid",
            "app_name",
            "title",
            "bounds",
            "layer",
            "z_index",
            "is_on_screen",
        ] {
            assert!(
                w.pointer(&format!("/{key}")).is_some(),
                "window record missing field {key}: {w}"
            );
        }
        // bounds shape
        for k in &["x", "y", "width", "height"] {
            assert!(
                w.pointer(&format!("/bounds/{k}")).is_some(),
                "bounds missing {k}"
            );
        }
        // Swift omits these on Windows (SPI unavailable); explicitly assert
        // they are NOT present.
        assert!(
            w.get("on_current_space").is_none(),
            "on_current_space should be omitted on Windows"
        );
        assert!(
            w.get("space_ids").is_none(),
            "space_ids should be omitted on Windows"
        );
    }

    let csi = v.pointer("/result/structuredContent/current_space_id");
    assert!(
        csi.is_some() && csi.unwrap().is_null(),
        "current_space_id should be null on Windows; got {:?}",
        csi
    );

    // Pid-filter warning path.
    let v2 = client.call("list_windows", json!({"pid":u32::MAX}));
    let t2 = v2
        .pointer("/result/content/0/text")
        .and_then(|t| t.as_str())
        .unwrap_or("");
    assert!(
        t2.starts_with("⚠️ No windows found for pid"),
        "Expected ⚠️-prefixed warning for bogus pid, got: {t2:?}"
    );

    println!("\n✅ PASS: text header, structuredContent fields + bounds shape, and pid-warning path all match Swift");
}

#[cfg(not(target_os = "windows"))]
fn main() {}

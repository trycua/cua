// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Opt-in: `launch_app` works when the driver runs inside a host that is not the `cua-driver` executable (#9614).
//!
//! `launch_app` makes its LaunchServices call from a clean copy of the running executable. Under the SDK that
//! executable is the host (here, this test binary), which does not answer the helper argument. The call must still
//! launch the app. Needs a macOS session with a window server and starts Calculator; run it in a disposable VM:
//!
//! ```text
//! cargo test -p cua-driver-sdk --test embedded_launch_app_macos -- --ignored --nocapture
//! ```
#![cfg(target_os = "macos")]

use cua_driver_sdk::CuaDriver;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "launches Calculator in a window-server session"]
async fn launch_app_launches_from_a_host_that_is_not_the_driver() {
    let driver = CuaDriver::create(None).expect("create the in-process runtime");
    let result = driver
        .call_tool(
            "launch_app".to_owned(),
            r#"{"bundle_id":"com.apple.calculator"}"#.to_owned(),
        )
        .await
        .expect("call launch_app");
    println!("launch_app -> {}", result.raw_json);
    let pid = result
        .structured_json
        .as_deref()
        .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
        .and_then(|value| value.get("pid").and_then(|pid| pid.as_i64()));
    if let Some(pid) = pid.filter(|pid| *pid > 0) {
        let _ = std::process::Command::new("kill")
            .arg(pid.to_string())
            .status();
    }
    assert!(
        !result.is_error,
        "launch_app failed: code {:?}: {}",
        result.error_code, result.text
    );
}

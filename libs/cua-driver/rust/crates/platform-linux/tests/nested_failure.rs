// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

#![cfg(target_os = "linux")]

#[tokio::test]
async fn failed_nesting_refuses_before_any_host_observation() {
    let dir = tempfile::tempdir().unwrap();
    for key in [
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "NIRI_SOCKET",
        "SWAYSOCK",
        "CUA_INJECT_SOCKET",
        "LIBEI_SOCKET",
    ] {
        std::env::set_var(key, "host");
    }
    std::env::set_var("CUA_WAYLAND_NEST", "1");
    std::env::set_var("CUA_WAYLAND_NEST_COMPOSITOR", dir.path().join("absent"));
    std::env::set_var("XDG_RUNTIME_DIR", dir.path());
    let registry = platform_linux::register_tools();
    assert!(std::env::var_os("DISPLAY").is_none());
    assert_ne!(std::env::var("WAYLAND_DISPLAY").as_deref(), Ok("host"));
    for name in ["list_windows", "get_screen_size", "get_desktop_state"] {
        let result = registry.invoke(name, serde_json::json!({})).await;
        assert_eq!(result.is_error, Some(true), "{name}: {result:?}");
        assert_eq!(
            result.structured_content.as_ref().unwrap()["refusal"]["code"],
            "desktop_unavailable",
            "{name}: {result:?}"
        );
    }
}

// SPDX-License-Identifier: MIT

#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt;

#[test]
fn nested_registries_clear_the_host_own_the_child_and_refuse_failed_restarts() {
    std::env::remove_var("DISPLAY");
    std::env::remove_var("WAYLAND_DISPLAY");
    std::env::remove_var("CUA_WAYLAND_NEST");
    let _registry = platform_linux::register_tools();
    let directory = tempfile::tempdir().unwrap();
    let compositor = directory.path().join("compositor");
    std::fs::write(
        &compositor,
        r#"#!/usr/bin/python3
import os, socket
assert not any(k in os.environ for k in ('DISPLAY', 'WAYLAND_DISPLAY', 'NIRI_SOCKET', 'SWAYSOCK', 'HYPRLAND_INSTANCE_SIGNATURE', 'UMBRIEL_SOCKET'))
sock=socket.socket(socket.AF_UNIX)
sock.bind(os.path.join(os.environ["XDG_RUNTIME_DIR"], "wayland-1"))
sock.listen()
while True:
    conn,_=sock.accept()
    conn.close()
"#,
    )
    .unwrap();
    std::fs::set_permissions(&compositor, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::env::set_var("XDG_RUNTIME_DIR", directory.path());
    std::env::set_var(
        "DBUS_SESSION_BUS_ADDRESS",
        format!("unix:path={}/missing-bus", directory.path().display()),
    );
    std::env::set_var("CUA_WAYLAND_NEST", "1");
    let host = [
        "NIRI_SOCKET",
        "HYPRLAND_INSTANCE_SIGNATURE",
        "SWAYSOCK",
        "UMBRIEL_SOCKET",
        "CUA_INJECT_SOCKET",
        "LIBEI_SOCKET",
        "DISPLAY",
    ];
    for key in host {
        std::env::set_var(key, "host");
    }
    std::env::set_var("CUA_WAYLAND_NEST_COMPOSITOR", compositor);
    std::env::set_var(platform_linux::wayland::ENABLE_WAYLAND_ENV, "1");
    let nested = platform_linux::register_tools();
    for key in host {
        assert!(std::env::var_os(key).is_none());
    }
    assert!(platform_linux::session::is_wayland());
    assert_eq!(std::env::var("WAYLAND_DISPLAY").unwrap(), "wayland-1");
    std::env::set_var("PATH", directory.path());
    let error = match cua_driver_core::video::start_video(&directory.path().join("recording.mp4")) {
        Ok(video) => {
            let _ = video.stop();
            panic!("video cannot start without a recorder executable");
        }
        Err(error) => error.to_string(),
    };
    assert!(error.contains("wf-recorder not found"), "{error}");
    drop(nested);
    assert!(!directory.path().join(".cua-nested-display").exists());
    assert!(std::os::unix::net::UnixStream::connect(directory.path().join("wayland-1")).is_err());

    // Share one process because the environment and the runtime are global.
    // After teardown a failed restart must never revive the host desktop.
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(failed_nesting_refuses_before_any_host_observation());
}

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

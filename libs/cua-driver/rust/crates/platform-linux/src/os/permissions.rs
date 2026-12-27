// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::{
    desktop_state::spawn_blocking,
    os_backend::{LinuxPermissions, PermissionReport},
};
use x11rb::rust_connection::RustConnection;

/// Linux has no permission prompts, so this only reads what works.
pub(super) async fn read() -> PermissionReport {
    // Window enumeration and input injection need X11.
    let x11 = spawn_blocking(|| RustConnection::connect(None).is_ok()).await;
    // A session bus alone proves nothing: in a container `/run/user` exists
    // while no accessibility bus answers, and every tree is empty.
    let atspi = spawn_blocking(crate::health_report::probe_a11y_bus).await;
    PermissionReport::Linux(Box::new(LinuxPermissions {
        x11: x11.unwrap_or(false),
        wayland_display: std::env::var("WAYLAND_DISPLAY").ok(),
        wayland_enabled: crate::wayland::is_wayland(),
        atspi: atspi.unwrap_or(false),
        session_bus: std::env::var("DBUS_SESSION_BUS_ADDRESS").ok(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `wayland_enabled` is the route this session takes, not the env var: the
    /// compositor turns it on by default, and only a Wayland session has it.
    #[tokio::test]
    async fn wayland_enabled_reports_the_route_the_session_takes() {
        const CHILD: &str = "CUA_TEST_CHECK_PERMISSIONS_WAYLAND";
        if let Ok(expected) = std::env::var(CHILD) {
            let PermissionReport::Linux(facts) = read().await else {
                panic!("not a Linux report");
            };
            assert_eq!(facts.wayland_enabled.to_string(), expected, "{facts:?}");
            return;
        }
        let sway = ("SWAYSOCK", "/run/cua-test/sway.sock");
        let display = ("WAYLAND_DISPLAY", "/run/cua-test/wayland-1");
        let switch = |value| (crate::wayland::ENABLE_WAYLAND_ENV, value);
        for (session, enabled) in [
            (&[display, sway][..], true),
            (&[display, sway, switch("0")], false),
            (&[display, ("XDG_CURRENT_DESKTOP", "labwc")], false),
            (
                &[display, ("XDG_CURRENT_DESKTOP", "labwc"), switch("1")],
                true,
            ),
            (&[sway, switch("1")], false),
        ] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "os::permissions::tests::wayland_enabled_reports_the_route_the_session_takes",
                ])
                .env_clear()
                .envs(session.iter().copied())
                .env(CHILD, enabled.to_string());
            if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
                child.env("LD_LIBRARY_PATH", path);
            }
            let result = child.output().unwrap();
            assert!(result.status.success(), "{session:?}: {result:?}");
            assert!(
                String::from_utf8_lossy(&result.stdout).contains("1 passed"),
                "{result:?}"
            );
        }
    }
}

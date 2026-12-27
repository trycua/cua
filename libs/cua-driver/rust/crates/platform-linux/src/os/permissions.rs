// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::permissions_report::{report, Found};
use cua_driver_core::{desktop_state::spawn_blocking, os_backend::PermissionReport};
use x11rb::rust_connection::RustConnection;

pub(super) async fn read() -> PermissionReport {
    report(find().await)
}

/// Linux has no permission prompts, so this only reads what works.
async fn find() -> Found {
    // Window enumeration and input injection need X11.
    let x11 = spawn_blocking(|| RustConnection::connect(None).is_ok()).await;
    // A session bus alone proves nothing: in a container `/run/user` exists
    // while no accessibility bus answers, and every tree is empty.
    let atspi = spawn_blocking(crate::health_report::probe_a11y_bus).await;
    Found {
        x11: x11.unwrap_or(false),
        wayland_display: std::env::var("WAYLAND_DISPLAY").ok(),
        wayland_enabled: crate::wayland::is_wayland(),
        atspi: atspi.unwrap_or(false),
        session_bus: std::env::var("DBUS_SESSION_BUS_ADDRESS").ok(),
    }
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
            let facts = find().await;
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
            let dir = tempfile::tempdir().unwrap();
            let test =
                "os::permissions::tests::wayland_enabled_reports_the_route_the_session_takes";
            let mut child = crate::test_env::child(test, dir.path());
            child.envs(session.iter().copied());
            crate::test_env::assert_passes(child.env(CHILD, enabled.to_string()));
        }
    }
}

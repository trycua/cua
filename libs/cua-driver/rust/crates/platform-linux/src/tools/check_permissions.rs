// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::{protocol::ToolResult, tool::ToolDef};
use serde_json::{json, Value};

// ── check_permissions ─────────────────────────────────────────────────────────

pub(super) fn def() -> ToolDef {
    ToolDef {
        name: "check_permissions".into(),
        description: "Check required permissions for cua-driver-rs on Linux.".into(),
        input_schema: json!({"type":"object","properties":{"prompt":{"type":"boolean","description":"Accepted and ignored: Linux has no permission prompts, so the call only reports state."}},"additionalProperties":false}),
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
    }
}

pub(super) async fn check_permissions(_args: Value) -> ToolResult {
    // Check X11 connectivity (required for window enumeration and input injection).
    let x11_ok = tokio::task::spawn_blocking(|| {
        x11rb::rust_connection::RustConnection::connect(None).is_ok()
    })
    .await
    .unwrap_or(false);

    // Check AT-SPI: not merely "is there a session bus?" but "does
    // org.a11y.Bus actually answer on it?" — the previous env-var-or-
    // /run/user heuristic false-passed exactly the headless/container case
    // (/run/user exists, but no a11y bus → empty trees). Probe for real.
    let dbus_address = std::env::var("DBUS_SESSION_BUS_ADDRESS").ok();
    let atspi_ok = tokio::task::spawn_blocking(crate::health_report::probe_a11y_bus)
        .await
        .unwrap_or(false);

    let wayland_display = std::env::var("WAYLAND_DISPLAY").ok();
    let atspi_status = if atspi_ok {
        match &dbus_address {
            Some(a) => format!("✅ org.a11y.Bus reachable (DBUS_SESSION_BUS_ADDRESS={a})"),
            None => "✅ org.a11y.Bus reachable".to_string(),
        }
    } else if dbus_address.is_none() {
        "❌ no session bus (DBUS_SESSION_BUS_ADDRESS unset and none auto-discovered) — \
         AT-SPI trees will be empty; start the daemon inside the desktop session"
            .to_string()
    } else {
        "❌ session bus present but org.a11y.Bus has no owner — enable accessibility \
         (gsettings set org.gnome.desktop.interface toolkit-accessibility true) / \
         start at-spi-bus-launcher"
            .to_string()
    };
    let wayland_enabled = crate::wayland::is_wayland();
    let status_text = format!(
        "X11 display: {}\nWayland: {}\nAT-SPI (D-Bus): {}\nXSendEvent injection: {}",
        if x11_ok {
            "✅ connected"
        } else {
            "❌ DISPLAY not set or X11 unavailable"
        },
        wayland_status(wayland_display.as_deref(), wayland_enabled),
        atspi_status,
        if x11_ok {
            "✅ available"
        } else {
            "❌ requires X11"
        }
    );
    ToolResult::text(status_text)
        .with_structured(json!({ "x11": x11_ok, "wayland": wayland_display.is_some(), "wayland_enabled": wayland_enabled, "atspi": atspi_ok, "dbus_session_bus_address": dbus_address, "xsend_event": x11_ok }))
}

/// The `Wayland:` line for this session's `WAYLAND_DISPLAY`, where `enabled`
/// is whether the driver takes the native backend in it.
fn wayland_status(wayland_display: Option<&str>, enabled: bool) -> String {
    use crate::wayland::ENABLE_WAYLAND_ENV;
    match wayland_display {
        Some(s) if enabled => {
            format!("✅ Wayland session (WAYLAND_DISPLAY={s}) — native backend ON")
        }
        Some(s) => format!(
            "⚠️  Wayland session (WAYLAND_DISPLAY={s}) — native backend OFF, X11 routes through \
             XWayland; set {ENABLE_WAYLAND_ENV}=1 to turn it on"
        ),
        None => "❌ not a Wayland session".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wayland_line_names_the_switch_only_while_the_backend_is_off() {
        let on = wayland_status(Some("wayland-1"), true);
        assert!(
            on.contains("wayland-1") && on.contains("native backend ON"),
            "{on}"
        );
        assert!(!on.contains(crate::wayland::ENABLE_WAYLAND_ENV), "{on}");
        let off = wayland_status(Some("wayland-1"), false);
        assert!(
            off.contains("native backend OFF") && off.contains("CUA_DRIVER_RS_ENABLE_WAYLAND=1"),
            "{off}"
        );
        assert_eq!(wayland_status(None, false), "❌ not a Wayland session");
    }

    /// `wayland_enabled` is the route this session takes, not the env var: the
    /// compositor turns it on by default, and only a Wayland session has it.
    #[tokio::test]
    async fn wayland_enabled_reports_the_route_the_session_takes() {
        const CHILD: &str = "CUA_TEST_CHECK_PERMISSIONS_WAYLAND";
        if let Ok(expected) = std::env::var(CHILD) {
            let result = check_permissions(json!({})).await;
            let state = result.structured_content.unwrap();
            assert_eq!(state["wayland_enabled"].to_string(), expected, "{state:?}");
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
                    "tools::check_permissions::tests::wayland_enabled_reports_the_route_the_session_takes",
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

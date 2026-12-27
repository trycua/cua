// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::os_backend::PermissionReport;
use serde::Serialize;

/// What the session offers the driver.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Found {
    /// An X11 connection opened.
    pub(super) x11: bool,
    /// `WAYLAND_DISPLAY`.
    pub(super) wayland_display: Option<String>,
    /// The driver takes its native Wayland backend in this session.
    pub(super) wayland_enabled: bool,
    /// `org.a11y.Bus` answers on the session bus.
    pub(super) atspi: bool,
    /// `DBUS_SESSION_BUS_ADDRESS`.
    pub(super) session_bus: Option<String>,
}

#[derive(Serialize)]
struct Facts {
    x11: bool,
    wayland: bool,
    wayland_enabled: bool,
    atspi: bool,
    dbus_session_bus_address: Option<String>,
    xsend_event: bool,
}

pub(super) fn report(found: Found) -> PermissionReport {
    let (x11, xsend) = if found.x11 {
        ("✅ connected", "✅ available")
    } else {
        ("❌ DISPLAY not set or X11 unavailable", "❌ requires X11")
    };
    let atspi = match (&found.session_bus, found.atspi) {
        (Some(address), true) => {
            format!("✅ org.a11y.Bus reachable (DBUS_SESSION_BUS_ADDRESS={address})")
        }
        (None, true) => "✅ org.a11y.Bus reachable".into(),
        (None, false) => "❌ no session bus (DBUS_SESSION_BUS_ADDRESS unset and none \
             auto-discovered) — AT-SPI trees will be empty; start the daemon inside the desktop \
             session"
            .into(),
        (Some(_), false) => "❌ session bus present but org.a11y.Bus has no owner — enable \
             accessibility (gsettings set org.gnome.desktop.interface toolkit-accessibility \
             true) / start at-spi-bus-launcher"
            .into(),
    };
    let text = format!(
        "X11 display: {x11}\nWayland: {}\nAT-SPI (D-Bus): {atspi}\nXSendEvent injection: {xsend}",
        wayland(found.wayland_display.as_deref(), found.wayland_enabled),
    );
    let facts = Facts {
        x11: found.x11,
        wayland: found.wayland_display.is_some(),
        wayland_enabled: found.wayland_enabled,
        atspi: found.atspi,
        dbus_session_bus_address: found.session_bus,
        xsend_event: found.x11,
    };
    PermissionReport::new(text, facts)
}

fn wayland(display: Option<&str>, enabled: bool) -> String {
    match display {
        Some(s) if enabled => {
            format!("✅ Wayland session (WAYLAND_DISPLAY={s}) — native backend ON")
        }
        Some(s) => format!(
            "⚠️  Wayland session (WAYLAND_DISPLAY={s}) — native backend OFF, X11 routes through \
             XWayland; set CUA_DRIVER_RS_ENABLE_WAYLAND=1 to turn it on"
        ),
        None => "❌ not a Wayland session".to_string(),
    }
}

#[test]
fn the_wayland_line_names_the_switch_only_while_the_backend_is_off() {
    let on = wayland(Some("wayland-1"), true);
    assert!(
        on.contains("wayland-1") && on.contains("native backend ON"),
        "{on}"
    );
    assert!(!on.contains("CUA_DRIVER_RS_ENABLE_WAYLAND"), "{on}");
    let off = wayland(Some("wayland-1"), false);
    assert!(
        off.contains("OFF") && off.contains("CUA_DRIVER_RS_ENABLE_WAYLAND=1"),
        "{off}"
    );
    assert_eq!(wayland(None, false), "❌ not a Wayland session");
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LinuxPermissions {
    /// An X11 connection opened.
    pub x11: bool,
    /// `WAYLAND_DISPLAY`.
    pub wayland_display: Option<String>,
    /// The driver takes its native Wayland backend in this session.
    pub wayland_enabled: bool,
    /// `org.a11y.Bus` answers on the session bus.
    pub atspi: bool,
    /// `DBUS_SESSION_BUS_ADDRESS`.
    pub session_bus: Option<String>,
}

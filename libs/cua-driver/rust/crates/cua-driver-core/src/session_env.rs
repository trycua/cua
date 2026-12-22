// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Session identity shared by the Linux runtime and the embedded host launcher.
//! Inheritance is deliberately separate from caller-supplied overrides. In
//! particular, an IPC endpoint can confer permission to inject input.

pub const LINUX_SESSION_ENV: &[&str] = &[
    "DISPLAY",
    "XAUTHORITY",
    "WAYLAND_DISPLAY",
    "CUA_DRIVER_RS_ENABLE_WAYLAND",
    "XDG_RUNTIME_DIR",
    "XDG_SESSION_TYPE",
    "XDG_CURRENT_DESKTOP",
    "XDG_SESSION_DESKTOP",
    "DESKTOP_SESSION",
    "KDE_FULL_SESSION",
    "DBUS_SESSION_BUS_ADDRESS",
    "HYPRLAND_INSTANCE_SIGNATURE",
    "NIRI_SOCKET",
    "SWAYSOCK",
    "UMBRIEL_SOCKET",
    "CUA_INJECT_SOCKET",
    "LIBEI_SOCKET",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "CUA_WAYLAND_NEST",
    "CUA_WAYLAND_NEST_COMPOSITOR",
];

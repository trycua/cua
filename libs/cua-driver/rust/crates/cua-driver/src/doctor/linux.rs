// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Linux probes: the display server and windows as the driver routes them,
//! KWin capture and the accessibility bus.

use super::{count, kwin, Probe, Report};
use platform_linux::desktop::{desktop, Desktop, ENABLE_WAYLAND_ENV};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub(super) fn append_platform_probes(report: &mut Report) {
    // Classified the way the driver routes it, not from the raw variables
    // alone: a Wayland session takes the X11 routes through XWayland while the
    // native backend is off.
    let desktop = desktop();
    let display = std::env::var("DISPLAY").ok().filter(|v| !v.is_empty());
    let wayland = std::env::var("WAYLAND_DISPLAY").ok();
    report.push(display_server_probe(
        desktop,
        display.as_deref(),
        wayland.as_deref(),
    ));
    report.push(if matches!(desktop, Desktop::Wayland(_)) {
        wayland_windows_probe(platform_linux::wayland::list_windows_dispatch(None).len())
    } else {
        x11_windows_probe(platform_linux::x11::list_windows(None).len())
    });
    if let Some(probe) = kwin::capture_probe(desktop) {
        report.push(probe);
    }
    report.push(accessibility_bus_probe());
}

/// The display server of a session the driver classified as `desktop`.
/// `display` is a non-empty `DISPLAY`; `wayland` is `WAYLAND_DISPLAY` as set.
fn display_server_probe(desktop: Desktop, display: Option<&str>, wayland: Option<&str>) -> Probe {
    let label = "display server";
    let w = wayland.unwrap_or_default();
    match (desktop, display) {
        (Desktop::X11, None) => Probe::warn(
            label,
            "neither DISPLAY nor WAYLAND_DISPLAY set — window-driving tools will fail",
        )
        .with_detail(
            "run from an interactive X11 or Wayland desktop session, or set DISPLAY or \
             WAYLAND_DISPLAY explicitly.",
        ),
        (Desktop::X11, Some(d)) => Probe::ok(label, format!("X11 (DISPLAY={d})")),
        (Desktop::XWayland(_), Some(d)) => Probe::ok(
            label,
            format!("Wayland+XWayland (WAYLAND_DISPLAY={w}, DISPLAY={d})"),
        )
        .with_detail(format!(
            "Window discovery, capture and input take the X11 routes through XWayland \
             and reach only X11 clients. Set {ENABLE_WAYLAND_ENV}=1 for the native \
             Wayland backend."
        )),
        (Desktop::XWayland(_), None) => Probe::warn(
            label,
            format!("Wayland only (WAYLAND_DISPLAY={w}, DISPLAY unset)"),
        )
        .with_detail(format!(
            "Without the native backend, window discovery, capture and input take the X11 \
             routes, which need XWayland. Start your session with XWayland enabled, or set \
             {ENABLE_WAYLAND_ENV}=1 for the native Wayland backend."
        )),
        (Desktop::Wayland(_), display) => {
            let display = display
                .map(|d| format!(", DISPLAY={d}"))
                .unwrap_or_default();
            Probe::ok(
                label,
                format!("native Wayland (WAYLAND_DISPLAY={w}{display})"),
            )
            .with_detail(format!(
                "The health_report tool's wayland_backend check lists the compositor \
                     protocols the native backend can use. Set {ENABLE_WAYLAND_ENV}=0 for the \
                     X11 routes instead."
            ))
        }
    }
}

/// No windows can also mean an unreachable display, so neither probe claims a
/// connection failure.
fn x11_windows_probe(windows: usize) -> Probe {
    let label = "X11 connection";
    if windows == 0 {
        return Probe::warn(
            label,
            "no top-level windows returned (possible disconnected or inaccessible X11 display)",
        );
    }
    let windows = count(windows, "visible top-level window");
    Probe::ok(label, format!("connected, {windows}"))
}

fn wayland_windows_probe(windows: usize) -> Probe {
    let label = "Wayland windows";
    if windows == 0 {
        return Probe::warn(
            label,
            "no top-level windows returned (no app window open, or the compositor offers no \
             window listing the native backend can read)",
        );
    }
    Probe::ok(label, count(windows, "top-level window"))
}

/// The at-spi daemon advertises its bus in `AT_SPI_BUS`; without it, ask the
/// session bus for `org.a11y.Bus`.
fn accessibility_bus_probe() -> Probe {
    let label = "AT-SPI";
    if let Some(address) = std::env::var("AT_SPI_BUS").ok().filter(|v| !v.is_empty()) {
        return Probe::ok(label, format!("bus address present (AT_SPI_BUS={address})"));
    }
    if accessibility_bus_answers(Duration::from_secs(3)) {
        return Probe::ok(label, "org.a11y.Bus reachable via session bus");
    }
    Probe::warn(label, "accessibility bus not reachable").with_detail(
        "install at-spi2-core and ensure the user session has D-Bus running for get_window_state to work.",
    )
}

/// Bounded, because a hung session bus would otherwise hang `doctor`.
fn accessibility_bus_answers(timeout: Duration) -> bool {
    let Ok(mut gdbus) = Command::new("gdbus")
        .args(["introspect", "--session"])
        .args(["--dest", "org.a11y.Bus"])
        .args(["--object-path", "/org/a11y/bus"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = Instant::now() + timeout;
    cua_driver_core::process::wait_or_kill(&mut gdbus, deadline, Duration::from_millis(15))
        .is_ok_and(|status| status.is_some_and(|status| status.success()))
}

#[cfg(test)]
mod tests {
    use super::super::Status;
    use super::*;

    /// Every session kind `doctor` can classify, as the driver routes it.
    #[test]
    fn display_server_probe_follows_the_driver_route() {
        use platform_linux::desktop::Compositor;
        let opt_in = format!("{ENABLE_WAYLAND_ENV}=1");
        let detail = |probe: &Probe| probe.detail.clone().unwrap_or_default();

        let none = display_server_probe(Desktop::X11, None, None);
        assert_eq!(none.status, Status::Warn);
        assert!(none
            .message
            .starts_with("neither DISPLAY nor WAYLAND_DISPLAY"));

        let x11 = display_server_probe(Desktop::X11, Some(":0"), None);
        assert_eq!(
            (x11.status, x11.message.as_str()),
            (Status::Ok, "X11 (DISPLAY=:0)")
        );

        let xwayland = display_server_probe(
            Desktop::XWayland(Compositor::Other),
            Some(":1"),
            Some("wayland-0"),
        );
        assert_eq!(xwayland.status, Status::Ok);
        assert_eq!(
            xwayland.message,
            "Wayland+XWayland (WAYLAND_DISPLAY=wayland-0, DISPLAY=:1)"
        );
        assert!(detail(&xwayland).contains(&opt_in), "{xwayland:?}");

        // With the backend off, a Wayland-only session has no route: it needs
        // XWayland or the native backend, and the warning names both.
        let wayland_only = display_server_probe(
            Desktop::XWayland(Compositor::Other),
            None,
            Some("wayland-0"),
        );
        assert_eq!(wayland_only.status, Status::Warn);
        assert_eq!(
            wayland_only.message,
            "Wayland only (WAYLAND_DISPLAY=wayland-0, DISPLAY unset)"
        );
        assert!(
            detail(&wayland_only).contains("XWayland"),
            "{wayland_only:?}"
        );
        assert!(detail(&wayland_only).contains(&opt_in), "{wayland_only:?}");

        // With the backend on, it is the route: no XWayland needed, with or
        // without a DISPLAY beside it. The detail names the way back.
        let opt_out = format!("{ENABLE_WAYLAND_ENV}=0");
        let native =
            display_server_probe(Desktop::Wayland(Compositor::Other), None, Some("wayland-1"));
        assert_eq!(native.status, Status::Ok);
        assert_eq!(native.message, "native Wayland (WAYLAND_DISPLAY=wayland-1)");
        assert!(!detail(&native).contains("XWayland"), "{native:?}");
        assert!(detail(&native).contains(&opt_out), "{native:?}");
        let hybrid = display_server_probe(
            Desktop::Wayland(Compositor::Hyprland),
            Some(":1"),
            Some("wayland-1"),
        );
        assert_eq!(hybrid.status, Status::Ok);
        assert_eq!(
            hybrid.message,
            "native Wayland (WAYLAND_DISPLAY=wayland-1, DISPLAY=:1)"
        );
    }

    #[test]
    fn native_wayland_window_probe_counts_what_list_windows_would_return() {
        let empty = wayland_windows_probe(0);
        assert_eq!(
            (empty.label, empty.status),
            ("Wayland windows", Status::Warn)
        );
        let one = wayland_windows_probe(1);
        assert_eq!(
            (one.status, one.message.as_str()),
            (Status::Ok, "1 top-level window")
        );
        let two = wayland_windows_probe(2);
        assert_eq!(
            (two.status, two.message.as_str()),
            (Status::Ok, "2 top-level windows")
        );
    }
}

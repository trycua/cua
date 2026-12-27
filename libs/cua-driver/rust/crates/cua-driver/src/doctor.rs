// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver doctor`: the binary, the daemon, permissions, the desktop
//! backend and screen capture, one line each.
//!
//! Only an `[err]` makes the command fail. A warning can be the expected
//! state, such as no interactive desktop in CI.

use cua_driver_core::daemon::{probe_presence, DaemonPresence};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Ok,
    Warn,
    Err,
}

#[derive(Debug, Serialize)]
struct Probe {
    label: &'static str,
    status: Status,
    message: String,
    /// More lines, indented under the message in text mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

impl Probe {
    fn new(status: Status, label: &'static str, message: impl Into<String>) -> Self {
        Self {
            label,
            status,
            message: message.into(),
            detail: None,
        }
    }

    fn ok(label: &'static str, message: impl Into<String>) -> Self {
        Self::new(Status::Ok, label, message)
    }

    fn warn(label: &'static str, message: impl Into<String>) -> Self {
        Self::new(Status::Warn, label, message)
    }

    fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

/// The probe results of one `doctor` run.
#[derive(Debug)]
pub struct Report(Vec<Probe>);

impl Report {
    pub fn has_errors(&self) -> bool {
        self.0.iter().any(|probe| probe.status == Status::Err)
    }

    pub fn to_text(&self) -> String {
        let mut text = String::new();
        for probe in &self.0 {
            let tag = match probe.status {
                Status::Ok => "ok  ",
                Status::Warn => "warn",
                Status::Err => "err ",
            };
            text += &format!("[{tag}] {}: {}\n", probe.label, probe.message);
            for line in probe.detail.iter().flat_map(|detail| detail.lines()) {
                text += &format!("         {line}\n");
            }
        }
        text
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "ok": !self.has_errors(),
            "probes": self.0,
            // The running binary's source revision and executable digest: what
            // `cua doctor --expect cua-driver=...` checks.
            "build": cua_driver_core::build_info::current(),
        })
    }
}

/// Run every probe. Read-only.
pub fn run() -> Report {
    let socket = crate::serve::default_socket_path();
    let mut probes = vec![
        binary(),
        daemon(&socket, probe_presence(&socket)),
        telemetry(),
    ];
    platform::append(&mut probes);
    Report(probes)
}

fn binary() -> Probe {
    let build = cua_driver_core::build_info::current();
    let path = std::env::current_exe().and_then(std::fs::canonicalize);
    let path = path.map_or_else(|error| error.to_string(), |path| path.display().to_string());
    Probe::ok(
        "binary",
        format!(
            "cua-driver {} ({}-{})",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::ARCH,
            std::env::consts::OS
        ),
    )
    .detail(format!(
        "path: {path}\ngit: {}\nsha256: {}",
        build.git_sha, build.exe_sha256
    ))
}

fn daemon(socket: &str, presence: DaemonPresence) -> Probe {
    let label = "daemon";
    match presence {
        DaemonPresence::Serving { pid, .. } => {
            Probe::ok(label, format!("running on {socket} (pid {pid})"))
        }
        DaemonPresence::Absent => Probe::ok(label, format!("not running on {socket}")),
        DaemonPresence::Starting { .. } => {
            Probe::warn(label, format!("starting or stopping on {socket}"))
        }
        DaemonPresence::Stale { .. } => Probe::warn(
            label,
            format!("not running; a stopped daemon left {socket}"),
        )
        .detail("The next `cua-driver serve` clears it."),
    }
}

fn telemetry() -> Probe {
    let status = crate::telemetry::status();
    let state = if status.enabled {
        "enabled"
    } else {
        "disabled"
    };
    Probe::ok("telemetry", format!("{state} via {}", status.source))
}

#[cfg(target_os = "linux")]
mod platform {
    use super::Probe;
    use platform_linux::desktop::{desktop, Compositor, Desktop, ENABLE_WAYLAND_ENV};
    use platform_linux::kwin_registration::requires_desktop_entry;
    use platform_linux::wayland::{kwin_access, list_windows_dispatch};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    pub(super) fn append(probes: &mut Vec<Probe>) {
        // As the driver routes it: a Wayland session takes the X11 routes
        // through XWayland while the native backend is off.
        let desktop = desktop();
        let set = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        probes.push(display_server(
            desktop,
            set("DISPLAY"),
            set("WAYLAND_DISPLAY"),
        ));
        probes.push(if matches!(desktop, Desktop::Wayland(_)) {
            windows("Wayland windows", list_windows_dispatch(None).len())
        } else {
            windows(
                "X11 connection",
                platform_linux::x11::list_windows(None).len(),
            )
        });
        probes.push(accessibility_bus());
        probes.extend(kwin_capture(desktop));
    }

    pub(super) fn display_server(
        desktop: Desktop,
        display: Option<String>,
        wayland: Option<String>,
    ) -> Probe {
        let label = "display server";
        let wayland = wayland.unwrap_or_default();
        match (desktop, display) {
            (Desktop::X11, Some(display)) => Probe::ok(label, format!("X11 (DISPLAY={display})")),
            (Desktop::X11, None) => Probe::warn(
                label,
                "neither DISPLAY nor WAYLAND_DISPLAY set; window tools will fail",
            )
            .detail("Run from an interactive X11 or Wayland desktop session."),
            (Desktop::XWayland(_), Some(display)) => Probe::ok(
                label,
                format!("Wayland+XWayland (WAYLAND_DISPLAY={wayland}, DISPLAY={display})"),
            )
            .detail(format!(
                "Only X11 clients are reachable. Set {ENABLE_WAYLAND_ENV}=1 for the native Wayland backend."
            )),
            (Desktop::XWayland(_), None) => Probe::warn(
                label,
                format!("Wayland only (WAYLAND_DISPLAY={wayland}, DISPLAY unset)"),
            )
            .detail(format!(
                "Enable XWayland, or set {ENABLE_WAYLAND_ENV}=1 for the native Wayland backend."
            )),
            (Desktop::Wayland(_), _) => {
                Probe::ok(label, format!("native Wayland (WAYLAND_DISPLAY={wayland})"))
            }
        }
    }

    /// No windows can also mean an unreachable display, so this never claims a
    /// connection failure.
    fn windows(label: &'static str, count: usize) -> Probe {
        match count {
            0 => Probe::warn(
                label,
                "no top-level windows returned (nothing open, or the display is not reachable)",
            ),
            _ => Probe::ok(label, format!("connected, {count} top-level windows")),
        }
    }

    fn accessibility_bus() -> Probe {
        let label = "AT-SPI";
        let advertised = std::env::var("AT_SPI_BUS").is_ok_and(|address| !address.is_empty());
        if advertised || accessibility_bus_answers() {
            return Probe::ok(label, "accessibility bus reachable");
        }
        Probe::warn(label, "accessibility bus not reachable").detail(
            "Install at-spi2-core and run a D-Bus session bus for get_window_state to work.",
        )
    }

    /// Bounded, because a hung session bus would otherwise hang `doctor`.
    fn accessibility_bus_answers() -> bool {
        let gdbus = Command::new("gdbus")
            .args(["introspect", "--session", "--dest", "org.a11y.Bus"])
            .args(["--object-path", "/org/a11y/bus"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut gdbus) = gdbus else { return false };
        let deadline = Instant::now() + Duration::from_secs(3);
        cua_driver_core::process::wait_or_kill(&mut gdbus, deadline, Duration::from_millis(15))
            .is_ok_and(|status| status.is_some_and(|status| status.success()))
    }

    fn kwin_capture(desktop: Desktop) -> Option<Probe> {
        let native = match desktop {
            Desktop::Wayland(Compositor::Other) => true,
            Desktop::XWayland(Compositor::Other) => false,
            _ => return None,
        };
        let (status, version) = kwin_access::doctor_status(native)?;
        let needs_entry = requires_desktop_entry(version.map(|(release, _)| release));
        let refused = status.setting != kwin_access::Setting::Off
            && needs_entry
            && !matches!(status.entry, kwin_access::Entry::Current(_));
        let probe = if status.kept_off || refused {
            Probe::warn("KWin capture", "KWin withholds exact window capture")
        } else {
            Probe::ok("KWin capture", status.setting.as_str())
        };
        Some(probe.detail(kwin_access::report()))
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::Probe;

    pub(super) fn append(probes: &mut Vec<Probe>) {
        probes.push(app_bundle(crate::bundle::app_bundle_path().as_ref()));
        probes.extend(permissions(crate::cli::permissions::current().as_ref()));
        let secure = platform_macos::input::diagnostics::secure_event_input_enabled();
        probes.push(match secure {
            Some(_) => Probe::ok("backend", "the main thread responds to input queries"),
            None => Probe::warn("backend", "the main thread did not respond"),
        });
    }

    /// macOS does not reliably attribute permissions to a symlinked app.
    fn app_bundle(app: &std::path::Path) -> Probe {
        let (label, shown) = ("app bundle", app.display());
        if app.is_symlink() {
            return Probe::warn(label, format!("{shown} is a symlink")).detail(
                "macOS does not reliably grant Screen Recording to a symlinked app. Replace it \
                 with a real copy and restart the daemon.",
            );
        }
        match app.is_dir() {
            true => Probe::ok(label, shown.to_string()),
            false => Probe::ok(label, format!("{shown} not present")),
        }
    }

    fn permissions(status: Option<&serde_json::Value>) -> Vec<Probe> {
        let Some(status) = status else {
            return vec![Probe::warn("permissions", "Cua Driver did not report them")
                .detail("Run `cua-driver permissions status`.")];
        };
        let grant = |label, field: &str| match status[field] == true {
            true => Probe::ok(label, "granted"),
            false => {
                Probe::warn(label, "not granted").detail("Run `cua-driver permissions grant`.")
            }
        };
        let mut probes = vec![
            grant("accessibility", "accessibility"),
            grant("screen recording", "screen_recording"),
        ];
        if status["screen_recording_capturable"] == false {
            probes.push(Probe::warn("capture", "a test screenshot failed"));
        }
        probes
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use super::{Probe, Status};
    use platform_windows::diagnostics as diag;

    pub(super) fn append(probes: &mut Vec<Probe>) {
        probes.push(session(&diag::desktop_state()));
        probes.push(ui_automation(diag::ui_automation_available()));
        let windows = platform_windows::win32::list_windows(None).len();
        probes.push(Probe::ok("windows", format!("{windows} visible")));
    }

    /// SSH and most services land in Session 0, which has no interactive
    /// desktop, so every window and capture tool finds nothing there.
    fn session(desktop: &diag::DesktopState) -> Probe {
        let (label, summary) = ("interactive session", desktop.summary());
        match desktop.session_id {
            Some(0) => Probe::warn(
                label,
                "running in Session 0 (services); window tools will return empty results",
            )
            .detail("Run cua-driver from an interactive logon: RDP, console, or `cua-driver autostart enable`."),
            Some(session) if desktop.has_foreground_window() => {
                Probe::ok(label, format!("session {session} has a desktop ({summary})"))
            }
            Some(session) if desktop.input_desktop_is_default() => Probe::warn(
                label,
                format!("session {session} has no foreground window ({summary})"),
            ),
            _ => Probe::warn(label, format!("no usable input desktop ({summary})"))
                .detail("The RDP or console session is usually locked or disconnected."),
        }
    }

    /// A check that only timed out is a warning: window listing uses Win32.
    fn ui_automation(result: Result<(), String>) -> Probe {
        let label = "UI Automation";
        match result {
            Ok(()) => Probe::ok(label, "available"),
            Err(error) if diag::is_degraded_ui_automation_error(&error) => {
                Probe::warn(label, error)
            }
            Err(error) => Probe::new(Status::Err, label, error),
        }
    }

    #[cfg(test)]
    #[test]
    fn only_a_genuine_ui_automation_failure_fails_doctor() {
        assert_eq!(ui_automation(Ok(())).status, Status::Ok);
        for (error, status) in [
            (
                "UI Automation is busy with an earlier timed-out health probe; window listing still uses Win32.",
                Status::Warn,
            ),
            ("CoCreateInstance(CUIAutomation) failed: Class not registered (0x80040154)", Status::Err),
        ] {
            assert_eq!(ui_automation(Err(error.to_owned())).status, status, "{error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_renders_as_tagged_text_and_as_json() {
        let mut report = Report(vec![
            Probe::ok("a", "alpha"),
            Probe::warn("b", "bravo").detail("two\nlines"),
        ]);
        assert!(!report.has_errors(), "a warning does not fail doctor");
        report.0.push(Probe::new(Status::Err, "c", "charlie"));
        assert_eq!(
            report.to_text(),
            "[ok  ] a: alpha\n[warn] b: bravo\n         two\n         lines\n[err ] c: charlie\n"
        );
        let json = report.to_json();
        assert_eq!(json["ok"], false);
        assert_eq!(
            json["probes"],
            serde_json::json!([
                { "label": "a", "status": "ok", "message": "alpha" },
                { "label": "b", "status": "warn", "message": "bravo", "detail": "two\nlines" },
                { "label": "c", "status": "err", "message": "charlie" },
            ])
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_display_server_follows_the_route_the_driver_takes() {
        use platform_linux::desktop::{Compositor, Desktop};
        let probe = |desktop, display: Option<&str>, wayland: Option<&str>| {
            platform::display_server(
                desktop,
                display.map(str::to_owned),
                wayland.map(str::to_owned),
            )
        };
        let other = Compositor::Other;
        for (desktop, display, wayland, status, message) in [
            (Desktop::X11, None, None, Status::Warn, "neither DISPLAY"),
            (
                Desktop::X11,
                Some(":0"),
                None,
                Status::Ok,
                "X11 (DISPLAY=:0)",
            ),
            (
                Desktop::XWayland(other),
                Some(":1"),
                Some("w"),
                Status::Ok,
                "Wayland+XWayland",
            ),
            (
                Desktop::XWayland(other),
                None,
                Some("w"),
                Status::Warn,
                "Wayland only",
            ),
            (
                Desktop::Wayland(other),
                None,
                Some("w"),
                Status::Ok,
                "native Wayland",
            ),
        ] {
            let probe = probe(desktop, display, wayland);
            assert_eq!(probe.status, status, "{probe:?}");
            assert!(probe.message.starts_with(message), "{probe:?}");
        }
    }
}

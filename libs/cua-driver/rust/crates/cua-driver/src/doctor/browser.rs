// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Browser readiness, strictly read-only: never modifies browser files,
//! connects to a debugging endpoint, or starts a browser or a daemon.

use super::{Probe, Report};
use cua_driver_core::authorization::{
    active_grants_from_status, launch_grants_from_status, GrantStatus,
};
use cua_driver_core::browser::{
    probe_active_port, ActivePortStatus, BrowserPlatform, BrowserProduct, ACTIVE_PORT,
};
use cua_driver_core::daemon::{probe_presence, request_authorization_status, DaemonPresence};
#[cfg(target_os = "linux")]
use platform_linux::browser_platform::LinuxBrowserPlatform as Platform;
#[cfg(target_os = "macos")]
use platform_macos::browser::MacOsBrowserPlatform as Platform;
#[cfg(target_os = "windows")]
use platform_windows::browser_platform::WindowsBrowserPlatform as Platform;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const PRODUCTS: [(&str, BrowserProduct); 7] = [
    ("Google Chrome", BrowserProduct::GoogleChrome),
    ("Chromium", BrowserProduct::Chromium),
    ("Microsoft Edge", BrowserProduct::MicrosoftEdge),
    ("Brave", BrowserProduct::Brave),
    ("Vivaldi", BrowserProduct::Vivaldi),
    ("Helium", BrowserProduct::Helium),
    ("Dia", BrowserProduct::Dia),
];

const EXISTING_PROFILE: &str = "existing_profile";

pub(super) fn append_probes(report: &mut Report) {
    report.push(grant_probe(&DaemonGrant::read(
        &crate::serve::default_socket_path(),
    )));
    report.push(binaries_probe(&Platform.executables()));
    let checks: Vec<_> = PRODUCTS
        .into_iter()
        .filter_map(|(browser, product)| {
            let profile = Platform.default_profile(product)?;
            Some(ActivePortCheck::read(browser, &profile))
        })
        .collect();
    report.push(active_ports_probe(&checks, cfg!(target_os = "macos")));
}

// ── Existing-profile grant ────────────────────────────────────────────────

/// What the running daemon says about the existing-profile grant.
#[derive(Debug, PartialEq, Eq)]
enum DaemonGrant {
    NotRunning,
    Unavailable(String),
    /// A daemon too old to report its grants.
    Omitted,
    Reported {
        granted: bool,
        permission_mode: Option<String>,
        launch_grants: Vec<String>,
        active_grants: Vec<GrantStatus>,
    },
}

impl DaemonGrant {
    fn read(socket_path: &str) -> Self {
        match probe_presence(socket_path) {
            DaemonPresence::Absent | DaemonPresence::Stale { .. } => return Self::NotRunning,
            DaemonPresence::Starting { .. } => {
                return Self::Unavailable("daemon is starting".to_owned());
            }
            DaemonPresence::Serving { .. } => {}
        }
        match request_authorization_status(socket_path) {
            Ok(status) => Self::from_status(&status),
            Err(error) => Self::Unavailable(error.to_string()),
        }
    }

    fn from_status(status: &Value) -> Self {
        let launch = launch_grants_from_status(status);
        let active = active_grants_from_status(status);
        let granted = match (&active, &launch) {
            (Some(active), _) => active.iter().any(|entry| entry.grant == EXISTING_PROFILE),
            (None, Some(launch)) => launch.contains(EXISTING_PROFILE),
            (None, None) => return Self::Omitted,
        };
        Self::Reported {
            granted,
            permission_mode: status["permission_mode"].as_str().map(str::to_owned),
            launch_grants: launch.into_iter().flatten().collect(),
            active_grants: active.unwrap_or_default(),
        }
    }
}

fn grant_probe(grant: &DaemonGrant) -> Probe {
    let label = "Browser: existing-profile grant";
    let running = |granted: Option<bool>| json!({ "daemon_running": true, "existing_profile_grant": granted });
    match grant {
        DaemonGrant::Reported {
            granted: true,
            permission_mode,
            launch_grants,
            active_grants,
        } => {
            let mode = permission_mode.as_deref().unwrap_or("standard");
            let entries: String = active_grants
                .iter()
                .filter(|entry| entry.grant == EXISTING_PROFILE)
                .map(|entry| format!("{}; ", crate::grant::format_grant_status_entry(entry)))
                .collect();
            let mut data = running(Some(true));
            data["permission_mode"] = json!(permission_mode);
            data["launch_grants"] = json!(launch_grants);
            data["active_grants"] = json!(active_grants);
            Probe::ok(
                label,
                format!("enabled on running daemon ({entries}mode: {mode})"),
            )
            .with_data(data)
        }
        DaemonGrant::Reported {
            permission_mode, ..
        } => {
            let probe = match permission_mode.as_deref() {
                Some("unrestricted") => {
                    Probe::ok(label, "not set (running daemon is in unrestricted mode)")
                }
                Some("bounded") => Probe::ok(
                    label,
                    "not granted (bounded mode uses capability manifest; isolated browsers still work)",
                )
                .with_detail(
                    "Add a matching existing_profiles entry to the approved capability manifest \
                     to attach to an existing browser profile.",
                ),
                _ => Probe::ok(label, "not granted (isolated browsers still work)").with_detail(
                    "To attach to your running browser's profile without restarting, run \
                     `cua-driver grant existing-profile` (add `--browser <name>` to scope it \
                     or `--ttl <dur>` to expire it), or run `cua-driver stop` and restart \
                     the driver with `--grant existing-profile`.",
                ),
            };
            let mut data = running(Some(false));
            data["permission_mode"] = json!(permission_mode);
            data["launch_grants"] = json!([]);
            data["active_grants"] = json!([]);
            probe.with_data(data)
        }
        DaemonGrant::NotRunning => Probe::ok(
            label,
            "daemon not running (grant at startup or with `cua-driver grant existing-profile` once running)",
        )
        .with_detail(
            "Pass `--grant existing-profile` to `cua-driver mcp` or `cua-driver serve` at \
             startup, or run `cua-driver grant existing-profile` once the daemon is running \
             to attach to an existing browser profile; isolated browsers need no grant.",
        )
        .with_data(json!({ "daemon_running": false, "existing_profile_grant": null })),
        DaemonGrant::Omitted => {
            let mut data = running(None);
            data["reason"] = json!("launch_grants_omitted");
            Probe::warn(
                label,
                "unknown (running daemon did not report launch_grants)",
            )
            .with_detail(
                "Restart or update the running daemon so `authorization_status` reports active \
                 launch grants.",
            )
            .with_data(data)
        }
        DaemonGrant::Unavailable(error) => {
            let mut data = running(None);
            data["error"] = json!(error);
            Probe::warn(
                label,
                "unknown (could not query running daemon authorization status)",
            )
            .with_detail(error)
            .with_data(data)
        }
    }
}

// ── Installed browsers ────────────────────────────────────────────────────

fn binaries_probe(checked: &[PathBuf]) -> Probe {
    let label = "Browser: Chromium binaries";
    let shown = |path: &PathBuf| path.display().to_string();
    let detected: Vec<_> = checked
        .iter()
        .filter(|path| path.is_file())
        .map(shown)
        .collect();
    let checked: Vec<_> = checked.iter().map(shown).collect();
    let probe = match detected.len() {
        0 => Probe::warn(label, "none found in standard locations").with_detail(
            "Install Google Chrome, Microsoft Edge, Brave, or Chromium for isolated or CDP \
             browser automation.",
        ),
        1 => Probe::ok(label, "1 binary found").with_detail(&detected[0]),
        found => {
            Probe::ok(label, format!("{found} binaries found")).with_detail(detected.join("\n"))
        }
    };
    probe.with_data(json!({ "detected": detected, "checked": checked }))
}

// ── DevToolsActivePort ────────────────────────────────────────────────────

struct ActivePortCheck {
    browser: &'static str,
    path: PathBuf,
    status: ActivePortStatus,
    profile_dir_exists: bool,
}

impl ActivePortCheck {
    fn read(browser: &'static str, profile: &Path) -> Self {
        Self {
            browser,
            path: profile.join(ACTIVE_PORT),
            status: probe_active_port(profile),
            profile_dir_exists: profile.is_dir(),
        }
    }
}

fn active_ports_probe(checks: &[ActivePortCheck], is_macos: bool) -> Probe {
    let label = "Browser: DevToolsActivePort";
    let (mut readable, mut denied, mut broken) = (Vec::new(), Vec::new(), Vec::new());
    let mut details = Vec::new();
    let mut profiles = Vec::new();
    for check in checks {
        let (browser, path) = (check.browser, check.path.display().to_string());
        let mut profile = json!({ "browser": browser, "path": path });
        let (status, detail) = match &check.status {
            ActivePortStatus::Readable(port) => {
                readable.push(browser);
                profile["port"] = json!(port);
                let detail =
                    format!("readable on port {port} ({path}; may be stale if browser is closed)");
                ("readable", detail)
            }
            ActivePortStatus::PermissionDenied => {
                denied.push(browser);
                ("permission_denied", format!("permission denied ({path})"))
            }
            ActivePortStatus::Invalid => {
                broken.push(browser);
                (
                    "invalid",
                    format!("present but unreadable/malformed ({path})"),
                )
            }
            ActivePortStatus::Error(error) => {
                broken.push(browser);
                profile["error"] = json!(error);
                ("error", format!("error ({path}): {error}"))
            }
            ActivePortStatus::NotFound if check.profile_dir_exists => (
                "absent",
                "not present (remote debugging off or not started with it)".to_owned(),
            ),
            ActivePortStatus::NotFound => continue,
        };
        profile["status"] = json!(status);
        profiles.push(profile);
        details.push(format!("{browser}: {detail}"));
    }

    let probe = if !denied.is_empty() {
        details.push(
            if is_macos {
                "On macOS, grant Full Disk Access to Cua Driver in System Settings > Privacy & \
                 Security > Full Disk Access, or use an isolated browser instead."
            } else {
                "Check filesystem permissions on the browser profile directory, or use an \
                 isolated browser instead."
            }
            .to_owned(),
        );
        Probe::warn(
            label,
            format!("permission denied for {}", denied.join(", ")),
        )
    } else if !readable.is_empty() {
        Probe::ok(label, format!("readable for {}", readable.join(", ")))
    } else if !broken.is_empty() {
        Probe::warn(
            label,
            format!("present but invalid/unreadable for {}", broken.join(", ")),
        )
    } else {
        details.push(
            "Enable remote debugging at chrome://inspect/#remote-debugging (or edge://, brave://, \
             helium://) to attach to an existing profile, or use an isolated browser."
                .to_owned(),
        );
        Probe::ok(label, "none found (remote debugging off)")
    };
    probe
        .with_detail(details.join("\n"))
        .with_data(json!({ "profiles": profiles }))
}

#[cfg(test)]
mod tests {
    use super::super::Status;
    use super::*;

    fn reported(granted: bool, mode: &str) -> DaemonGrant {
        DaemonGrant::Reported {
            granted,
            permission_mode: Some(mode.into()),
            launch_grants: Vec::new(),
            active_grants: Vec::new(),
        }
    }

    #[test]
    fn the_grant_probe_never_fails_doctor_and_says_how_to_grant() {
        for (grant, status, text) in [
            (reported(true, "standard"), Status::Ok, "(mode: standard)"),
            (
                reported(false, "standard"),
                Status::Ok,
                "--grant existing-profile",
            ),
            (
                reported(false, "bounded"),
                Status::Ok,
                "capability manifest",
            ),
            (
                reported(false, "unrestricted"),
                Status::Ok,
                "unrestricted mode",
            ),
            (DaemonGrant::NotRunning, Status::Ok, "daemon not running"),
            (DaemonGrant::Omitted, Status::Warn, "Restart or update"),
            (
                DaemonGrant::Unavailable("boom".into()),
                Status::Warn,
                "boom",
            ),
        ] {
            let probe = grant_probe(&grant);
            assert_eq!(probe.status, status, "{grant:?}");
            let said = format!("{} {}", probe.message, probe.detail.unwrap_or_default());
            assert!(said.contains(text), "{said}");
        }
    }

    #[test]
    fn active_grants_decide_over_launch_grants() {
        let granted = |status| match DaemonGrant::from_status(&status) {
            DaemonGrant::Reported { granted, .. } => Some(granted),
            _ => None,
        };
        let launch = json!(["existing_profile"]);
        assert_eq!(granted(json!({ "launch_grants": launch })), Some(true));
        assert_eq!(
            granted(json!({ "launch_grants": launch, "active_grants": [] })),
            Some(false)
        );
        assert_eq!(granted(json!({ "launch_grants": [] })), Some(false));
        assert_eq!(granted(json!({})), None);
    }

    #[test]
    fn the_binaries_probe_lists_what_is_installed() {
        let dir = tempfile::tempdir().unwrap();
        let (found, missing) = (dir.path().join("chromium"), dir.path().join("chrome"));
        std::fs::write(&found, "").unwrap();
        let none = binaries_probe(std::slice::from_ref(&missing));
        assert_eq!(none.status, Status::Warn);
        let one = binaries_probe(&[found.clone(), missing]);
        assert_eq!(
            (one.status, one.message.as_str()),
            (Status::Ok, "1 binary found")
        );
        let data = one.data.unwrap();
        assert_eq!(data["detected"], json!([found.display().to_string()]));
        assert_eq!(data["checked"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn the_active_port_probe_names_each_profile_state() {
        let check = |browser, status, profile_dir_exists| ActivePortCheck {
            browser,
            path: PathBuf::from("/var/empty/profile/DevToolsActivePort"),
            status,
            profile_dir_exists,
        };
        let probe = |checks: &[ActivePortCheck], is_macos| {
            let probe = active_ports_probe(checks, is_macos);
            (
                probe.status,
                probe.message,
                probe.detail.unwrap(),
                probe.data.unwrap(),
            )
        };

        let denied = [check(
            "Google Chrome",
            ActivePortStatus::PermissionDenied,
            false,
        )];
        let (status, _, detail, _) = probe(&denied, true);
        assert_eq!(status, Status::Warn);
        assert!(detail.contains("Full Disk Access"), "{detail}");
        let (status, _, detail, _) = probe(&denied, false);
        assert_eq!(status, Status::Warn);
        assert!(!detail.contains("Full Disk Access"), "{detail}");

        let (status, message, detail, data) = probe(
            &[
                check("Chromium", ActivePortStatus::Readable(9222), true),
                check("Brave", ActivePortStatus::NotFound, true),
                check("Dia", ActivePortStatus::NotFound, false),
            ],
            true,
        );
        assert_eq!(
            (status, message.as_str()),
            (Status::Ok, "readable for Chromium")
        );
        assert!(!detail.contains("/devtools/browser/"));
        let profiles = data["profiles"].as_array().unwrap();
        assert_eq!(profiles.len(), 2, "absent profile dirs are omitted");

        let (status, ..) = probe(&[check("Chrome", ActivePortStatus::Invalid, true)], true);
        assert_eq!(status, Status::Warn);
        let (status, _, detail, _) = probe(&[], true);
        assert_eq!(status, Status::Ok);
        assert!(detail.contains("chrome://inspect/#remote-debugging"));
    }

    #[test]
    fn reading_the_grant_never_creates_a_socket() {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("absent.sock");
        assert_eq!(
            DaemonGrant::read(absent.to_str().unwrap()),
            DaemonGrant::NotRunning
        );
        assert!(!absent.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_stale_daemon_is_not_running_and_a_starting_one_is_unavailable() {
        let dir = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = dir.path().join("driver.sock");
        let path = socket.to_str().unwrap();

        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        assert_eq!(DaemonGrant::read(path), DaemonGrant::NotRunning);

        let lock_path = cua_driver_core::paths::AppPaths::pipe_lock_for(path);
        let lock = std::fs::File::create(&lock_path).unwrap();
        lock.lock().unwrap();
        assert_eq!(
            DaemonGrant::read(path),
            DaemonGrant::Unavailable("daemon is starting".to_owned())
        );
    }
}

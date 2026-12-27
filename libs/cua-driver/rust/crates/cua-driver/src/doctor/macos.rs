// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS probes: leftovers of the old updater, input access, and which copy of
//! the app macOS launches and grants permissions to.

use super::command::run_program;
use super::permission_rows::{permission_row_probe, TccDatabases};
use super::{app_bundle, duplicate_copies, Probe, Report};
use serde_json::json;
use std::path::{Path, PathBuf};

pub(super) fn append_platform_probes(report: &mut Report) {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    let plist = Path::new(&home).join("Library/LaunchAgents/com.trycua.cua_driver_updater.plist");
    append_legacy_cleanup_probes(
        report,
        &plist,
        Path::new("/usr/local/bin/cua-driver-update"),
    );
    append_input_probes(
        report,
        platform_macos::permissions::status::input_monitoring_granted(),
        platform_macos::input::diagnostics::secure_event_input_enabled(),
    );
}

fn append_input_probes(report: &mut Report, monitoring: bool, secure: Option<bool>) {
    let access = if monitoring {
        "granted"
    } else {
        "not granted (optional, not used for sending input)"
    };
    report.push(
        Probe::ok("input monitoring", access).with_data(json!({ "input_monitoring": monitoring })),
    );
    let label = "secure event input";
    let input = match secure {
        Some(false) => Probe::ok(label, "inactive"),
        Some(true) => Probe::ok(
            label,
            "active; macOS hides key presses from event listeners, the driver still sends keys",
        ),
        None => Probe::warn(label, "unknown; the main thread did not respond"),
    };
    report.push(input.with_data(json!({ "secure_event_input_enabled": secure })));
}

/// Remove the updater LaunchAgent and script that old installs left behind,
/// reporting each.
fn append_legacy_cleanup_probes(report: &mut Report, plist: &Path, script: &Path) {
    let removed = |label, path: &Path, refused: &dyn Fn(std::io::Error) -> String| {
        if !path.exists() {
            return Probe::ok(label, "not present");
        }
        match std::fs::remove_file(path) {
            Ok(()) => Probe::ok(label, format!("removed stale {}", path.display())),
            Err(error) => Probe::warn(label, refused(error)),
        }
    };
    if plist.exists() {
        let _ = std::process::Command::new("launchctl")
            .arg("unload")
            .arg(plist)
            .status();
    }
    report.push(removed("legacy LaunchAgent", plist, &|error| {
        format!("could not remove {}: {error}", plist.display())
    }));
    report.push(removed("legacy update script", script, &|_| {
        let script = script.display();
        format!("{script} present and root-owned — remove with `sudo rm -f {script}`")
    }));
    report.push(Probe::ok(
        "permissions",
        "run `cua-driver permissions status` for Accessibility and Screen Recording access",
    ));
}

/// Whether the installed bundle is a real directory, other copies of the app
/// that macOS can launch instead, and permission rows tied to another path or
/// version. `fix` makes LaunchServices forget the other copies.
pub(super) fn append_install_hygiene_probes(report: &mut Report, fix: bool) {
    let active = PathBuf::from(crate::bundle::app_bundle_path());
    let app_name = crate::bundle::app_name();
    let cli_name = crate::bundle::cli_name();
    let running = std::env::current_exe().ok();
    for probe in app_bundle::app_bundle_probes(&active, running.as_deref(), app_name, cli_name) {
        report.push(probe);
    }
    report.push(duplicate_copies::duplicate_copies_probe(
        &active,
        app_name,
        crate::bundle::bundle_id(),
        fix,
        &run_program,
    ));
    let user_home = crate::bundle::app_paths().user_home;
    report.push(permission_row_probe(
        &active.join("Contents/MacOS").join(cli_name),
        &TccDatabases::read(user_home.as_deref(), &run_program),
        |bundle| duplicate_copies::bundle_version_of(bundle, &run_program),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_probes_warn_only_when_the_state_is_unknown() {
        let probes = |monitoring, secure| {
            let mut report = Report::default();
            append_input_probes(&mut report, monitoring, secure);
            let json = report.to_json();
            assert_eq!(json["ok"], true);
            json["probes"].clone()
        };

        let active = probes(false, Some(true));
        assert_eq!(active[0]["status"], "ok");
        assert_eq!(active[0]["data"]["input_monitoring"], false);
        assert_eq!(active[1]["status"], "ok");
        assert_eq!(active[1]["data"]["secure_event_input_enabled"], true);

        let unknown = probes(true, None);
        assert_eq!(unknown[0]["status"], "ok");
        assert_eq!(unknown[1]["status"], "warn");
        assert!(unknown[1]["data"]["secure_event_input_enabled"].is_null());
    }

    #[test]
    fn legacy_cleanup_removes_only_the_given_script() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("absent.plist");
        let script = dir.path().join("cua-driver-update");
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        let mut report = Report::default();
        append_legacy_cleanup_probes(&mut report, &plist, &script);
        assert!(!script.exists(), "the stale script is removed");
        let labels: Vec<_> = report.probes.iter().map(|probe| probe.label).collect();
        assert_eq!(
            labels,
            ["legacy LaunchAgent", "legacy update script", "permissions"]
        );
        assert_eq!(report.probes[0].message, "not present");
        assert!(report.probes[1].message.starts_with("removed stale "));
    }
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver update`, `check-update` and `channel`.

use super::{exit, print_json, usage};
use crate::release_channel::{self, ReleaseChannel};
use crate::telemetry::{UpdateApplyOutcome, UpdateCheckOutcome, UpdateFailureClass};
use crate::version_check::UpdateState;
use crate::{telemetry, updater, version_check};
use serde_json::json;

const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// Check for a newer release and, with `apply`, install it through the
/// canonical installer script (see [`crate::updater`]).
pub(super) fn run(apply: bool, json: bool) {
    if let Some(owner) = updater::update_owner() {
        return report(
            version_check::check_update_state_with_owner(false, Some(owner)),
            json,
        );
    }
    if apply && crate::bundle::is_local_installation() {
        eprintln!(
            "cua-driver-local is managed by scripts/install-local.sh (or install-local.ps1); \
             refusing to run the release installer from the local product."
        );
        exit(2);
    }
    let started_at = std::time::Instant::now();
    let daemon_was_running = apply && updater::daemon_is_running();
    // With `--json`, stdout carries only this snapshot, taken before any
    // install.
    if json {
        let state = version_check::check_update_state(false);
        print_json(&json!(state), true);
        if !apply {
            return version_check::capture_update_state(&state);
        }
    }

    let selected = selected_channel("Cannot read release channel");
    if !json {
        println!("Current version: {CURRENT}");
        println!("Checking for updates…");
    }
    let applied = |version: Option<&str>, outcome, failure| {
        if apply {
            telemetry::capture_update_apply_completed(
                version,
                outcome,
                failure,
                daemon_was_running,
                started_at.elapsed(),
            );
        }
    };

    let latest = version_check::fetch_latest_version().unwrap_or_else(|error| {
        telemetry::capture_update_checked(UpdateCheckOutcome::Unavailable);
        applied(
            None,
            UpdateApplyOutcome::Failed,
            UpdateFailureClass::CheckFailed,
        );
        tracing::debug!(target: "cua_driver::update", "fetch failed: {error:?}");
        if !json {
            println!("Could not check for updates: {error}");
        }
        exit(1);
    });
    // Keep the cache in step with what the user is told.
    version_check::record_latest(selected, &latest);
    let current = ReleaseChannel::from_version(CURRENT);
    if !version_check::update_is_available(&latest, CURRENT, current, selected) {
        telemetry::capture_update_checked(UpdateCheckOutcome::UpToDate);
        applied(
            Some(&latest),
            UpdateApplyOutcome::AlreadyCurrent,
            UpdateFailureClass::None,
        );
        if !json {
            println!("Already up to date.");
        }
        return;
    }
    telemetry::capture_update_checked(UpdateCheckOutcome::Available);
    if !json {
        println!("New version available: {latest}");
    }
    let installer = updater::manual_install_one_liner();
    if !apply {
        println!("\nRun with --apply to download and install it:");
        println!("  cua-driver update --apply");
        println!("\nOr reinstall directly:");
        println!("  {installer}");
        return;
    }

    if !json {
        println!("Downloading and installing cua-driver {latest}…");
    }
    telemetry::capture_update_apply_started(&latest, daemon_was_running);
    match updater::run_install_script(&latest) {
        Ok(status) if status.success() => {}
        Ok(status) => {
            applied(
                Some(&latest),
                UpdateApplyOutcome::Failed,
                UpdateFailureClass::InstallerExit,
            );
            let code = status.code().unwrap_or(1);
            eprintln!("Installation failed (exit {code}). Re-run install manually:");
            eprintln!("  {installer}");
            exit(code);
        }
        Err(error) => {
            applied(
                Some(&latest),
                UpdateApplyOutcome::Failed,
                UpdateFailureClass::InstallerLaunch,
            );
            eprintln!("Failed to launch installer: {error}");
            eprintln!(
                "  (is {} on PATH?)",
                if cfg!(windows) {
                    "powershell.exe"
                } else {
                    "bash + curl"
                }
            );
            exit(1);
        }
    }
    applied(
        Some(&latest),
        UpdateApplyOutcome::Installed,
        UpdateFailureClass::None,
    );
    version_check::invalidate_cache();
    if !json {
        println!("Installed cua-driver {latest}.");
    }
    if daemon_was_running {
        if cfg!(target_os = "macos") {
            println!("The installer reloads an active Cua Driver LaunchAgent. If you started serve manually, restart it with your original flags and environment.");
        } else {
            println!(
                "\nA daemon was running before the install. Restart it to pick up the new binary:"
            );
            println!("  cua-driver stop && cua-driver serve");
        }
    }
}

/// `check-update` never installs, and answers exactly like the
/// `check_for_update` MCP tool. An outdated install still exits 0; only a
/// check with no answer at all fails.
pub(super) fn check(json: bool, no_cache: bool) {
    report(version_check::check_update_state(no_cache), json);
}

fn report(state: UpdateState, json: bool) {
    version_check::capture_update_state(&state);
    let UpdateState {
        latest_version,
        error,
        ..
    } = &state;
    if json {
        print_json(&json!(state), true);
    } else {
        println!("Current: {}", state.current_version);
        match latest_version {
            Some(latest) if error.is_some() => println!("Latest:  {latest} (cached)"),
            Some(latest) => println!("Latest:  {latest}"),
            None => println!("Latest:  <unavailable>"),
        }
        match (latest_version, error) {
            (Some(_), Some(error)) => println!("\nCould not check for updates: {error}"),
            (None, Some(error)) => println!("\nUpdate check unavailable: {error}"),
            _ => {}
        }
        if latest_version.is_some() && state.update_available {
            println!("\nUpdate available. Run `cua-driver update --apply` to install.");
            if let Some(url) = &state.release_notes_url {
                println!("Release notes: {url}");
            }
        } else if latest_version.is_some() && error.is_none() {
            println!("\nYou're on the latest release.");
        }
    }
    if error.is_some() && latest_version.is_none() {
        exit(1);
    }
}

/// Show the release channel, or save `requested`. Saving never installs;
/// `update --apply` does.
pub(super) fn channel(requested: Option<&str>, json: bool) {
    let current = ReleaseChannel::from_version(CURRENT);
    let current_name = current.map(|channel| channel.as_str());
    if let Some(owner) = updater::update_owner() {
        let guidance = owner.guidance();
        if json {
            println!(
                "{}",
                json!({
                    "selected_channel": null,
                    "current_channel": current_name,
                    "current_version": CURRENT,
                    "error": guidance,
                })
            );
        } else {
            eprintln!("{guidance}");
        }
        exit(1);
    }
    let selected = match requested {
        None => selected_channel("Failed to read release channel"),
        Some(name) => {
            let channel = name.parse().unwrap_or_else(|error| usage(error));
            if let Err(error) = release_channel::set(channel) {
                eprintln!("Failed to save release channel: {error}");
                exit(1);
            }
            channel
        }
    };
    if json {
        println!(
            "{}",
            json!({
                "selected_channel": selected.as_str(),
                "current_channel": current_name,
                "current_version": CURRENT,
            })
        );
        return;
    }
    println!("Selected channel: {selected}");
    println!(
        "Current channel:  {}",
        current_name.unwrap_or("development")
    );
    if requested.is_some() && current != Some(selected) {
        println!("Run `cua-driver update --apply` to install the latest {selected} release.");
    }
}

fn selected_channel(problem: &str) -> ReleaseChannel {
    release_channel::selected().unwrap_or_else(|error| {
        eprintln!("{problem}: {error}");
        eprintln!(
            "Repair it with `cua-driver channel set stable` or `cua-driver channel set nightly`."
        );
        exit(1);
    })
}

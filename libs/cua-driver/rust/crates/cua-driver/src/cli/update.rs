// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver update`, `check-update` and `channel`.

use super::args::ChannelCommand;
use super::{exit, print_json};
use crate::release_channel::{self, ReleaseChannel};
use crate::telemetry;
use crate::updater;
use crate::version_check::{self, UpdateState};
use std::time::Instant;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const REPAIR_CHANNEL: &str =
    "Repair it with `cua-driver channel set stable` or `cua-driver channel set nightly`.";

/// `cua-driver check-update`. An outdated Driver is not a failure: scripts
/// read `update_available`. Only a lookup with no answer at all exits 1.
pub(super) fn check(json: bool, no_cache: bool) {
    print_state(&version_check::check_update_state(no_cache), json);
}

/// Report one explicit check to the user, and count its outcome.
fn print_state(state: &UpdateState, json: bool) {
    telemetry::capture_update_state(state);
    if json {
        print_json(&serde_json::json!(state), true);
    } else {
        println!("Current: {}", state.current_version);
        match (&state.latest_version, &state.error) {
            (Some(latest), Some(error)) => {
                println!("Latest:  {latest} (cached)\n\nCould not check for updates: {error}")
            }
            (Some(latest), None) => println!("Latest:  {latest}"),
            (None, Some(error)) => {
                println!("Latest:  <unavailable>\n\nUpdate check unavailable: {error}")
            }
            (None, None) => println!("Latest:  <unavailable>"),
        }
        if state.update_available {
            println!("\nUpdate available. Run `cua-driver update --apply` to install.");
            if let Some(url) = &state.release_notes_url {
                println!("Release notes: {url}");
            }
        } else if state.latest_version.is_some() && state.error.is_none() {
            println!("\nYou're on the latest release.");
        }
    }
    if state.error.is_some() && state.latest_version.is_none() {
        exit(1);
    }
}

/// `cua-driver update [--apply]`. `--apply` runs the canonical installer; see
/// [`crate::updater`] for why. With `--json`, stdout starts with the state from
/// before the install.
pub(super) fn update(apply: bool, json: bool) {
    if let Some(owner) = updater::update_owner() {
        print_state(
            &version_check::check_update_state_with_owner(false, Some(owner)),
            json,
        );
        return;
    }
    if apply && crate::bundle::is_local_installation() {
        eprintln!(
            "cua-driver-local is managed by scripts/install-local.sh (or install-local.ps1); \
             refusing to run the release installer from the local product."
        );
        exit(2);
    }
    let started = Instant::now();
    let daemon_was_running = apply && updater::daemon_is_running();
    let applied = |version: Option<&str>, outcome, failure| {
        if apply {
            telemetry::capture_update_applied(
                version,
                outcome,
                failure,
                daemon_was_running,
                started.elapsed(),
            );
        }
    };
    if json {
        let state = version_check::check_update_state(false);
        print_json(&serde_json::json!(state), true);
        if !apply {
            telemetry::capture_update_state(&state);
            return;
        }
    }
    let selected = release_channel::selected().unwrap_or_else(|error| {
        eprintln!("Cannot read release channel: {error}\n{REPAIR_CHANNEL}");
        exit(1);
    });
    let say = |text: &str| {
        if !json {
            println!("{text}");
        }
    };
    say(&format!(
        "Current version: {VERSION}\nChecking for updates…"
    ));
    let latest = version_check::fetch_latest_version().unwrap_or_else(|error| {
        telemetry::capture_update_check(None);
        applied(None, "failed", "check_failed");
        // Names the real cause: a GitHub rate limit is not a network failure.
        eprintln!("Could not check for updates: {error}");
        exit(1);
    });
    // Keep the cache in step with what the user was just told.
    version_check::record_latest(selected, &latest);
    let current = ReleaseChannel::from_version(VERSION);
    let available = version_check::update_is_available(&latest, VERSION, current, selected);
    telemetry::capture_update_check(Some(available));
    if !available {
        applied(Some(&latest), "already_current", "none");
        say("Already up to date.");
        return;
    }
    say(&format!("New version available: {latest}"));
    let manual = updater::manual_install_one_liner();
    if !apply {
        say(&format!(
            "\nRun with --apply to download and install it:\n  cua-driver update --apply\n\n\
             Or reinstall directly:\n  {manual}"
        ));
        return;
    }
    say(&format!("Downloading and installing cua-driver {latest}…"));
    // Asked before the install: the installer's `connect` step may add the pack
    // for one agent, and that is no reason to link every other one.
    let had_skill_pack = crate::skills::installed_pack().is_some();
    telemetry::capture_update_started(&latest, daemon_was_running);
    match updater::run_install_script(&latest) {
        Ok(status) if status.success() => {
            applied(Some(&latest), "installed", "none");
            // The answer from before this install is no longer the answer.
            version_check::invalidate_cache();
            say(&format!("Installed cua-driver {latest}."));
            if let Err(error) = updater::refresh_skill_pack(had_skill_pack) {
                eprintln!(
                    "Warning: the agent skill pack was not refreshed: {error}. cua-driver itself \
                     is updated. Run `cua-driver skills update` to retry."
                );
            }
            if daemon_was_running {
                say(if cfg!(target_os = "macos") {
                    "The installer reloads an active Cua Driver LaunchAgent. If you started serve manually, restart it with your original flags and environment."
                } else {
                    "\nA daemon was running before the install. Restart it to pick up the new binary:\n  cua-driver stop && cua-driver serve"
                });
            }
        }
        Ok(status) => {
            applied(Some(&latest), "failed", "installer_exit");
            let code = status.code().unwrap_or(1);
            eprintln!("Installation failed (exit {code}). Re-run install manually:\n  {manual}");
            exit(code);
        }
        Err(error) => {
            applied(Some(&latest), "failed", "installer_launch");
            let needs = if cfg!(windows) {
                "is powershell.exe on PATH?"
            } else {
                "is bash + curl on PATH?"
            };
            eprintln!("Failed to launch installer: {error}\n  ({needs})");
            exit(1);
        }
    }
}

/// `cua-driver channel`. Selecting a channel never installs by itself.
pub(super) fn channel(command: ChannelCommand, json: bool) {
    let current = ReleaseChannel::from_version(VERSION);
    let state = |selected: Option<ReleaseChannel>| {
        serde_json::json!({
            "selected_channel": selected.map(ReleaseChannel::as_str),
            "current_channel": current.map(ReleaseChannel::as_str),
            "current_version": VERSION,
        })
    };
    if let Some(owner) = updater::update_owner() {
        if json {
            let mut state = state(None);
            state["error"] = owner.guidance().into();
            print_json(&state, false);
        } else {
            eprintln!("{}", owner.guidance());
        }
        exit(1);
    }
    let (selected, changed) = match command {
        ChannelCommand::Status => {
            let selected = release_channel::selected().unwrap_or_else(|error| {
                eprintln!("Failed to read release channel: {error}\n{REPAIR_CHANNEL}");
                exit(1);
            });
            (selected, false)
        }
        ChannelCommand::Set { channel } => {
            if let Err(error) = release_channel::set(channel) {
                eprintln!("Failed to save release channel: {error}");
                exit(1);
            }
            (channel, true)
        }
    };
    if json {
        print_json(&state(Some(selected)), false);
        return;
    }
    println!("Selected channel: {selected}");
    let current_name = current.map_or("development", ReleaseChannel::as_str);
    println!("Current channel:  {current_name}");
    if changed && current != Some(selected) {
        println!("Run `cua-driver update --apply` to install the latest {selected} release.");
    }
}

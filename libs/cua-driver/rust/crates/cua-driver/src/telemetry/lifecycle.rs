// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Install and release registration, each recorded once per installation.

use std::ffi::OsStr;
use std::path::Path;

use serde_json::{json, Value};

use super::rollup::{has_daily_budget_available, reserve_daily_budget};
use super::store::*;
use super::{
    build_payload, current_epoch_secs, current_product_version, event, is_enabled, parse_env_bool,
    post_success, post_to_posthog, strict_release_version, Transport, ENV_INSTALL_CHANNEL,
    ENV_LIFECYCLE_WORKER, ENV_RELEASE_VERSION,
};

const LIFECYCLE_RETRY_BACKOFF_SECS: u64 = 15 * 60;
const INSTALL_CHANNELS: [&str; 5] = [
    "install_script",
    "update_apply",
    "python_package",
    "manual_binary",
    "first_run",
];
const FIRST_RUN_NOTICE: &str = "Cua Driver sends content-free product telemetry by default. Run `cua-driver telemetry disable` to stop it; `cua-driver telemetry status` shows the current setting.";

pub(super) fn release_version() -> String {
    crate::env_vars::var(ENV_RELEASE_VERSION)
        .and_then(|value| strict_release_version(&value))
        .unwrap_or_else(|| current_product_version().to_owned())
}

pub(super) fn install_channel() -> &'static str {
    let known = |value: String| {
        INSTALL_CHANNELS
            .into_iter()
            .find(|channel| *channel == value.trim())
    };
    crate::env_vars::var(ENV_INSTALL_CHANNEL)
        .and_then(known)
        .or_else(|| {
            let path = marker_path(TELEMETRY_INSTALL_CHANNEL_FILE_NAME)?;
            known(std::fs::read_to_string(path).ok()?)
        })
        .unwrap_or("first_run")
}

pub(super) fn lifecycle_properties() -> Value {
    json!({
        "install_channel": install_channel(),
        "product_version": release_version(),
    })
}

pub(super) fn lifecycle_is_current() -> bool {
    [
        marker_path(INSTALLATION_RECORDED_FILE_NAME),
        release_marker_path(&release_version()),
    ]
    .into_iter()
    .all(|marker| marker.is_some_and(|path| path.exists()))
}

pub(super) fn lifecycle_retry_deferred() -> bool {
    let now = current_epoch_secs();
    marker_path(TELEMETRY_RETRY_AFTER_FILE_NAME)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .is_some_and(|retry_after| {
            retry_after > now && retry_after - now <= LIFECYCLE_RETRY_BACKOFF_SECS
        })
}

fn defer_lifecycle_retry(home: &Path) {
    let retry_after = current_epoch_secs().saturating_add(LIFECYCLE_RETRY_BACKOFF_SECS);
    let _ = std::fs::write(
        home.join(TELEMETRY_RETRY_AFTER_FILE_NAME),
        retry_after.to_string(),
    );
}

/// Run lifecycle delivery in a hidden worker before CLI parsing. The normal
/// process only spawns this worker, so a blackholed telemetry endpoint cannot
/// delay MCP initialization, daemon startup, or finite CLI commands.
pub(crate) fn run_lifecycle_worker_if_requested() -> bool {
    if !parse_env_bool(ENV_LIFECYCLE_WORKER).unwrap_or(false) {
        return false;
    }
    if !lifecycle_is_current() {
        capture_install_with_poster(true, post_to_posthog);
    }
    true
}

pub(crate) fn spawn_first_run_registration_worker() {
    if let Ok(executable) = std::env::current_exe() {
        spawn_first_run_registration_worker_with_args(&executable, std::iter::empty::<&OsStr>());
    }
}

pub(super) fn spawn_first_run_registration_worker_with_args<S: AsRef<OsStr>>(
    executable: &Path,
    args: impl IntoIterator<Item = S>,
) -> Option<u32> {
    if !is_enabled() || lifecycle_is_current() || lifecycle_retry_deferred() {
        return None;
    }
    let home = telemetry_home_dir()?;
    // Probe the lifecycle lock before spawning so read-only homes and
    // concurrent startups never spawn a doomed or duplicate worker.
    let lock = try_lifecycle_lock(&home)?;
    get_or_create_install_id()?;
    let has_budget = has_daily_budget_available(&home, current_epoch_secs());
    drop(lock);
    if !has_budget {
        return None;
    }
    eprintln!("{FIRST_RUN_NOTICE}");
    cua_driver_core::process::ManagedChild::builder()
        .detached()
        .spawn_with_env(executable, args, [(ENV_LIFECYCLE_WORKER, "1")])
        .ok()
}

pub fn capture_install() {
    capture_install_with_poster(false, post_to_posthog);
}

/// Deliver whatever registration is missing. `first_run` announces telemetry
/// to the user before the first request.
pub(super) fn capture_install_with_poster(
    first_run: bool,
    mut post: impl FnMut(&Value) -> Result<u16, String>,
) {
    if !is_enabled() || lifecycle_retry_deferred() {
        return;
    }
    let Some(home) = telemetry_home_dir() else {
        return;
    };
    let Some(_lock) = try_lifecycle_lock(&home) else {
        return;
    };
    if !is_enabled() || lifecycle_retry_deferred() {
        return;
    }
    if lifecycle_is_current() {
        if first_run {
            let _ = remove_file_if_exists(&home.join(TELEMETRY_INSTALL_CHANNEL_FILE_NAME));
        }
        return;
    }
    if first_run {
        eprintln!("{FIRST_RUN_NOTICE}");
    }
    if let Some(identity) = get_or_create_install_id() {
        capture_install_for_identity_locked(&home, &identity, current_epoch_secs(), &mut post);
    }
}

pub(super) fn capture_install_for_identity_locked(
    home: &Path,
    identity: &InstallationIdentity,
    now: u64,
    post: &mut impl FnMut(&Value) -> Result<u16, String>,
) {
    // Never emit install registration or release events for ephemeral
    // (unpersisted) installation IDs.
    if !identity.persisted || !is_enabled() {
        return;
    }
    let properties = lifecycle_properties();
    for (event_name, marker) in [
        (
            event::INSTALLATION_REGISTERED,
            home.join(INSTALLATION_RECORDED_FILE_NAME),
        ),
        (
            event::RELEASE_INSTALLED,
            release_marker_path_in(home, &release_version()),
        ),
    ] {
        if marker.exists() {
            continue;
        }
        if !reserve_daily_budget(home, now) {
            return;
        }
        let payload = build_payload(event_name, &properties, identity, Transport::Cli);
        if !post_success(post, &payload, event_name) || write_marker(&marker).is_err() {
            return defer_lifecycle_retry(home);
        }
        if event_name == event::RELEASE_INSTALLED {
            let _ = remove_file_if_exists(&home.join(TELEMETRY_RETRY_AFTER_FILE_NAME));
            let _ = remove_file_if_exists(&home.join(TELEMETRY_INSTALL_CHANNEL_FILE_NAME));
        }
    }
}

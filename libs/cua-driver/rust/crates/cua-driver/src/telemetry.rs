// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Content-free product telemetry for Cua Driver.
//!
//! Routine telemetry is enabled by default on persistent, non-CI installs,
//! with precedence `DO_NOT_TRACK -> environment override -> explicit opt-out
//! (shared or local config) -> CI auto-disable -> persisted opt-in -> default`.
//! Disabling telemetry stops every request while retaining the local
//! installation ID. Normal uninstall also retains telemetry state;
//! `telemetry reset-id` and `uninstall --purge` are the explicit
//! identity-erasure paths.
//!
//! High-frequency usage (CLI completions, tool executions, MCP startup/session
//! counts, daemon starts, agent sessions, and update checks) is accumulated as
//! compact counters in a local disk-backed rollup file and flushed at most once
//! every 24 hours per install as `cua_driver_daily_summary`. All outbound
//! events share a persistent disk-backed cap of 10 events per 24 hours per
//! install and require a persisted installation ID.
//!
//! Event builders in this module accept only fixed event names and bounded
//! properties. They never receive prompts, tool arguments/results, typed text,
//! screenshots, accessibility trees, application/window names, URLs, paths,
//! raw cursor identifiers/configuration values, or raw errors.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

const POSTHOG_CAPTURE_URL: &str = "https://eu.i.posthog.com/capture/";
const POSTHOG_API_KEY: &str = "phc_eSkLnbLxsnYFaXksif1ksbrNzYlJShr35miFLDppF14";
const POSTHOG_TIMEOUT_SECS: u64 = 3;
const LIFECYCLE_RETRY_BACKOFF_SECS: u64 = 15 * 60;
const ROLLUP_STATE_VERSION: u32 = 1;
const DAILY_ROLLUP_INTERVAL_SECS: u64 = 24 * 60 * 60;
const DAILY_FLUSH_RETRY_BACKOFF_SECS: u64 = 60 * 60;
const DAILY_EVENT_CAP_PER_INSTALL: u32 = 10;
const MAX_ROLLUP_MAP_KEYS: usize = 128;
const ROLLUP_LOCK_RETRY_TIMEOUT: Duration = Duration::from_millis(50);
const ROLLUP_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(2);
const MAX_ROLLUP_FILE_BYTES: u64 = 64 * 1024;
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

const HOME_SUBDIRECTORY: &str = ".cua-driver";
const LEGACY_HOME_SUBDIRECTORY: &str = ".cua-driver-rs";
const CONFIG_FILE_NAME: &str = "config.json";
const CONFIG_ENABLED_KEY: &str = "telemetry_enabled";
const TELEMETRY_ID_FILE_NAME: &str = ".telemetry_id";
const TELEMETRY_IDENTITY_LOCK_FILE_NAME: &str = ".telemetry_identity.lock";
const TELEMETRY_LIFECYCLE_LOCK_FILE_NAME: &str = ".telemetry_lifecycle.lock";
const TELEMETRY_RETRY_AFTER_FILE_NAME: &str = ".telemetry_retry_after";
const TELEMETRY_INSTALL_CHANNEL_FILE_NAME: &str = ".telemetry_install_channel";
const INSTALLATION_RECORDED_FILE_NAME: &str = ".installation_recorded";
const RELEASE_RECORDED_DIRECTORY: &str = ".release_installed";
const ROLLUP_FILE_NAME: &str = "telemetry_rollup.json";
const ROLLUP_LOCK_FILE_NAME: &str = ".telemetry_rollup.lock";

pub const ENV_TELEMETRY_ENABLED: &str = "CUA_DRIVER_RS_TELEMETRY_ENABLED";
const ENV_TELEMETRY_ENABLED_COMPAT: &str = "CUA_TELEMETRY_ENABLED";
const ENV_TELEMETRY_DEBUG: &str = "CUA_DRIVER_RS_TELEMETRY_DEBUG";
const ENV_TELEMETRY_SYNTHETIC: &str = "CUA_DRIVER_TELEMETRY_SYNTHETIC";
const ENV_TELEMETRY_HOME: &str = "CUA_DRIVER_TELEMETRY_HOME";
const ENV_CLI_WRAPPED_CHILD: &str = "CUA_DRIVER_CLI_TELEMETRY_CHILD";
const ENV_CLI_COMPLETION_WORKER: &str = "CUA_DRIVER_CLI_TELEMETRY_WORKER";
const ENV_LIFECYCLE_WORKER: &str = "CUA_DRIVER_LIFECYCLE_TELEMETRY_WORKER";
const ENV_UPDATE_EVENT_WORKER: &str = "CUA_DRIVER_UPDATE_TELEMETRY_WORKER";
pub const ENV_INSTALL_CHANNEL: &str = "CUA_DRIVER_INSTALL_CHANNEL";
pub const ENV_RELEASE_VERSION: &str = "CUA_DRIVER_RELEASE_VERSION";

pub mod event {
    pub const INSTALLATION_REGISTERED: &str = "cua_driver_installation_registered";
    pub const RELEASE_INSTALLED: &str = "cua_driver_release_installed";
    pub const DAILY_SUMMARY: &str = "cua_driver_daily_summary";
    pub const SERVE_START_LEGACY: &str = "cua_driver_serve";
    pub const CLI_COMPLETED: &str = "cua_driver_cli_completed";
    pub const MCP_SESSION_STARTED: &str = "cua_driver_mcp_session_started";
    pub const MCP_TOOL_COMPLETED: &str = "cua_driver_mcp_tool_completed";
    pub const MCP_STARTUP_COMPLETED: &str = "cua_driver_mcp_startup_completed";
    pub const AGENT_SESSION_STARTED: &str = "cua_driver_agent_session_started";
    pub const AGENT_SESSION_ENDED: &str = "cua_driver_agent_session_ended";
    pub const PERMISSIONS_GATE_STARTED: &str = "cua_driver_permissions_gate_started";
    pub const PERMISSIONS_GATE_DISMISSED: &str = "cua_driver_permissions_gate_dismissed";
    pub const PERMISSIONS_GATE_COMPLETED: &str = "cua_driver_permissions_gate_completed";
    pub const UPDATE_CHECKED: &str = "cua_driver_update_checked";
    pub const UPDATE_APPLY_STARTED: &str = "cua_driver_update_apply_started";
    pub const UPDATE_APPLY_COMPLETED: &str = "cua_driver_update_apply_completed";
}

const INSPECTABLE_EVENTS: &[&str] = &[
    event::INSTALLATION_REGISTERED,
    event::RELEASE_INSTALLED,
    event::DAILY_SUMMARY,
    event::SERVE_START_LEGACY,
    event::CLI_COMPLETED,
    event::MCP_SESSION_STARTED,
    event::MCP_TOOL_COMPLETED,
    event::MCP_STARTUP_COMPLETED,
    event::AGENT_SESSION_STARTED,
    event::AGENT_SESSION_ENDED,
    event::PERMISSIONS_GATE_STARTED,
    event::PERMISSIONS_GATE_DISMISSED,
    event::PERMISSIONS_GATE_COMPLETED,
    event::UPDATE_CHECKED,
    event::UPDATE_APPLY_STARTED,
    event::UPDATE_APPLY_COMPLETED,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UpdateCheckSource {
    Background,
    Cli,
    Mcp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UpdateCheckOutcome {
    UpToDate,
    Available,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UpdateApplyOutcome {
    Installed,
    AlreadyCurrent,
    Failed,
}

impl UpdateApplyOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::AlreadyCurrent => "already_current",
            Self::Failed => "failed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UpdateFailureClass {
    None,
    CheckFailed,
    InstallerExit,
    InstallerLaunch,
}

impl UpdateFailureClass {
    fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::CheckFailed => "check_failed",
            Self::InstallerExit => "installer_exit",
            Self::InstallerLaunch => "installer_launch",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Cli,
    Daemon,
    McpStdio,
    McpHttp,
}

impl Transport {
    fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Daemon => "daemon",
            Self::McpStdio => "mcp_stdio",
            Self::McpHttp => "mcp_http",
        }
    }
}

#[derive(Clone, Debug)]
struct InstallationIdentity {
    id: String,
    persisted: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct TelemetryStatus {
    pub enabled: bool,
    pub source: &'static str,
    pub installation_id_present: bool,
    pub installation_id: Option<String>,
    pub registration_recorded: bool,
    pub current_release_recorded: bool,
}

pub fn is_enabled() -> bool {
    effective_enabled().0
}

fn effective_enabled() -> (bool, &'static str) {
    // The cross-tool opt-out wins over everything.
    if crate::env_vars::var("DO_NOT_TRACK").is_some_and(|v| {
        let v = v.trim();
        !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false")
    }) {
        return (false, "do_not_track");
    }
    if let Some(value) = parse_env_bool(ENV_TELEMETRY_ENABLED) {
        return (value, "environment");
    }
    if let Some(value) = parse_env_bool(ENV_TELEMETRY_ENABLED_COMPAT) {
        return (value, "environment_compat");
    }
    // The switches every Cua program shares: `CUA_TELEMETRY`, then
    // `cua config set telemetry off` / the Spaces app setting.
    if let Some(value) = parse_env_bool(cua_telemetry::config::ENV_TELEMETRY) {
        return (value, "environment_shared");
    }
    if shared_config_disabled() {
        return (false, "shared_config");
    }
    let persisted = persisted_enabled();
    if persisted == Some(false) {
        return (false, "persisted");
    }
    // Disable automatically in CI environments unless an explicit environment
    // override above opted in.
    if is_ci() {
        return (false, "ci");
    }
    if persisted == Some(true) {
        return (true, "persisted");
    }
    (true, "default")
}

/// `[telemetry] enabled = "off"` in `$CUA_HOME/config.toml` (outside
/// tests, `~/.cua/config.toml` when `CUA_HOME` is unset). Only an explicit
/// off counts here; on is the driver's own default.
fn shared_config_disabled() -> bool {
    let home = if cfg!(test) {
        crate::env_vars::var_os("CUA_HOME").map(PathBuf::from)
    } else {
        cua_telemetry::config::cua_home(&cua_telemetry::config::process_env)
    };
    home.is_some_and(|h| cua_telemetry::config::config_value(&h) == Some(false))
}

pub fn status() -> TelemetryStatus {
    let (enabled, source) = effective_enabled();
    let id = read_install_id();
    TelemetryStatus {
        enabled,
        source,
        installation_id_present: id.is_some(),
        installation_id: id.as_deref().map(redact_id),
        registration_recorded: marker_path(INSTALLATION_RECORDED_FILE_NAME)
            .is_some_and(|path| path.exists()),
        current_release_recorded: release_marker_path(current_product_version())
            .is_some_and(|path| path.exists()),
    }
}

pub fn set_enabled(enabled: bool) -> Result<(), String> {
    let path = config_path().ok_or_else(|| "home directory is unavailable".to_owned())?;
    let mut config = read_config();
    let object = config
        .as_object_mut()
        .ok_or_else(|| "telemetry config is not a JSON object".to_owned())?;
    object.insert(CONFIG_ENABLED_KEY.to_owned(), Value::Bool(enabled));
    write_json_atomic(&path, &config)
}

pub fn reset_id() -> Result<(), String> {
    let Some(home) = telemetry_home_dir() else {
        return Ok(());
    };
    let legacy = if crate::env_vars::var_os(ENV_TELEMETRY_HOME).is_none()
        && !crate::bundle::is_local_installation()
    {
        home_root().map(|root| root.join(LEGACY_HOME_SUBDIRECTORY))
    } else {
        None
    };
    reset_id_in_homes(&home, legacy.as_deref())
}

fn reset_id_in_homes(home: &Path, legacy: Option<&Path>) -> Result<(), String> {
    let lifecycle_lock = open_lock_file(home, TELEMETRY_LIFECYCLE_LOCK_FILE_NAME)?;
    lifecycle_lock
        .lock()
        .map_err(|error| format!("failed to lock telemetry lifecycle: {error}"))?;
    let identity_lock = open_lock_file(home, TELEMETRY_IDENTITY_LOCK_FILE_NAME)?;
    identity_lock
        .lock()
        .map_err(|error| format!("failed to lock telemetry identity: {error}"))?;
    let rollup_lock = open_lock_file(home, ROLLUP_LOCK_FILE_NAME)?;
    rollup_lock
        .lock()
        .map_err(|error| format!("failed to lock telemetry rollup: {error}"))?;
    remove_file_if_exists(&home.join(TELEMETRY_ID_FILE_NAME))?;
    remove_file_if_exists(&home.join(INSTALLATION_RECORDED_FILE_NAME))?;
    remove_file_if_exists(&home.join(TELEMETRY_RETRY_AFTER_FILE_NAME))?;
    remove_file_if_exists(&home.join(TELEMETRY_INSTALL_CHANNEL_FILE_NAME))?;
    remove_file_if_exists(&home.join(ROLLUP_FILE_NAME))?;
    let releases = home.join(RELEASE_RECORDED_DIRECTORY);
    if releases.exists() {
        std::fs::remove_dir_all(&releases)
            .map_err(|error| format!("failed to remove {}: {error}", releases.display()))?;
    }
    if let Some(legacy) = legacy {
        remove_file_if_exists(&legacy.join(TELEMETRY_ID_FILE_NAME))?;
        remove_file_if_exists(&legacy.join(INSTALLATION_RECORDED_FILE_NAME))?;
        remove_file_if_exists(&legacy.join(TELEMETRY_RETRY_AFTER_FILE_NAME))?;
        remove_file_if_exists(&legacy.join(TELEMETRY_INSTALL_CHANNEL_FILE_NAME))?;
        remove_file_if_exists(&legacy.join(ROLLUP_FILE_NAME))?;
        let legacy_releases = legacy.join(RELEASE_RECORDED_DIRECTORY);
        if legacy_releases.exists() {
            std::fs::remove_dir_all(&legacy_releases).map_err(|error| {
                format!("failed to remove {}: {error}", legacy_releases.display())
            })?;
        }
    }
    Ok(())
}

pub fn inspect_event(event_name: &str) -> Result<Value, String> {
    if !INSPECTABLE_EVENTS.contains(&event_name) {
        return Err(format!(
            "unknown telemetry event; expected one of: {}",
            INSPECTABLE_EVENTS.join(", ")
        ));
    }
    let identity = InstallationIdentity {
        id: "redacted-installation-id".to_owned(),
        persisted: read_install_id().is_some(),
    };
    let properties = match event_name {
        event::INSTALLATION_REGISTERED | event::RELEASE_INSTALLED => {
            lifecycle_properties(install_channel())
        }
        event::DAILY_SUMMARY => {
            let mut sample = RollupCounts {
                cli_commands_total: 1,
                tool_calls_total: 1,
                computer_actions_total: 1,
                sessions_started: 1,
                sessions_ended: 1,
                sessions_explicit: 1,
                ..RollupCounts::default()
            };
            increment_bounded_map(&mut sample.cli_commands, "other", 1);
            increment_bounded_map(&mut sample.tool_calls, "other", 1);
            increment_bounded_map(&mut sample.transports, Transport::Cli.as_str(), 1);
            increment_bounded_map(&mut sample.modalities, "window", 1);
            daily_summary_properties(&sample, DAILY_ROLLUP_INTERVAL_SECS)
        }
        event::CLI_COMPLETED => bounded_properties(&[
            ("command", Value::String("other".into())),
            ("tool_name", Value::String("not_applicable".into())),
            ("operation", Value::String("not_applicable".into())),
            ("computer_action", Value::Bool(false)),
            ("client_kind", Value::String("not_applicable".into())),
            ("success", Value::Bool(true)),
            ("exit_class", Value::String("success".into())),
            ("duration_bucket", Value::String("lt_100ms".into())),
        ]),
        event::MCP_SESSION_STARTED => bounded_properties(&[
            ("mcp_client", Value::String("unknown".into())),
            ("mcp_client_version_major", Value::String("unknown".into())),
            ("protocol_version", Value::String("unknown".into())),
            ("capability_tools", Value::Bool(false)),
            ("capability_roots", Value::Bool(false)),
            ("capability_sampling", Value::Bool(false)),
            ("capability_experimental", Value::Bool(false)),
            ("capability_elicitation_form", Value::Bool(false)),
            ("capability_elicitation_url", Value::Bool(false)),
            ("reported_provider", Value::String("unknown".into())),
            ("reported_model", Value::String("unknown".into())),
            ("reported_agent", Value::String("unknown".into())),
            (
                "reported_agent_version_major",
                Value::String("unknown".into()),
            ),
            ("execution_mode", Value::String(execution_mode().into())),
        ]),
        event::MCP_TOOL_COMPLETED => bounded_properties(&[
            ("tool_name", Value::String("other".into())),
            ("operation", Value::String("not_applicable".into())),
            ("computer_action", Value::Bool(false)),
            ("success", Value::Bool(true)),
            ("error_class", Value::String("none".into())),
            ("refusal_code", Value::String("none".into())),
            ("duration_bucket", Value::String("lt_10ms".into())),
            ("output_type", Value::String("empty".into())),
            ("output_size_bucket", Value::String("0".into())),
            ("execution_mode", Value::String(execution_mode().into())),
        ]),
        event::MCP_STARTUP_COMPLETED => bounded_properties(&[
            ("path", Value::String("daemon_proxy".into())),
            ("daemon", Value::String("already_running".into())),
            ("success", Value::Bool(true)),
            ("reason", Value::String("none".into())),
            ("duration_bucket", Value::String("lt_100ms".into())),
            ("execution_mode", Value::String(execution_mode().into())),
        ]),
        event::AGENT_SESSION_STARTED => bounded_properties(&[
            ("declaration", Value::String("start_session".into())),
            ("revived", Value::Bool(false)),
            ("concurrent_sessions_bucket", Value::String("1".into())),
            ("entry_transport", Value::String("mcp_stdio".into())),
            ("client_kind", Value::String("mcp".into())),
            ("execution_mode", Value::String(execution_mode().into())),
        ]),
        event::AGENT_SESSION_ENDED => bounded_properties(&[
            ("end_reason", Value::String("explicit".into())),
            ("duration_bucket", Value::String("lt_10s".into())),
            ("tool_count_bucket", Value::String("1_4".into())),
            ("computer_action_count_bucket", Value::String("1_4".into())),
            ("error_count_bucket", Value::String("0".into())),
            ("browser_refusal_count_bucket", Value::String("0".into())),
            ("had_successful_tool", Value::Bool(true)),
            ("had_successful_computer_action", Value::Bool(true)),
            ("used_browser", Value::Bool(true)),
            ("used_cursor_tools", Value::Bool(false)),
            ("used_recording", Value::Bool(false)),
            ("used_config_write", Value::Bool(false)),
            ("cursor_outcome_observed", Value::Bool(true)),
            ("cursor_overlay_enabled_at_end", Value::Bool(true)),
            ("cursor_theme", Value::String("default".into())),
            ("cursor_motion_customized", Value::Bool(false)),
            ("multi_cursor_bucket", Value::String("1".into())),
            ("observed_multiple_transports", Value::Bool(false)),
            ("client_kind", Value::String("mcp".into())),
            ("execution_mode", Value::String(execution_mode().into())),
        ]),
        event::PERMISSIONS_GATE_STARTED => bounded_properties(&[
            ("missing_accessibility", Value::Bool(true)),
            ("missing_screen_recording", Value::Bool(true)),
        ]),
        event::PERMISSIONS_GATE_DISMISSED => bounded_properties(&[
            ("missing_accessibility", Value::Bool(true)),
            ("missing_screen_recording", Value::Bool(true)),
            ("duration_bucket", Value::String("2s_9_999ms".into())),
        ]),
        event::PERMISSIONS_GATE_COMPLETED => bounded_properties(&[
            ("missing_accessibility", Value::Bool(true)),
            ("missing_screen_recording", Value::Bool(true)),
            ("panel_shown", Value::Bool(true)),
            ("dismissed", Value::Bool(false)),
            ("resolution", Value::String("granted".into())),
            ("duration_bucket", Value::String("2s_9_999ms".into())),
        ]),
        event::UPDATE_CHECKED => bounded_properties(&[
            ("source", Value::String("cli".into())),
            ("outcome", Value::String("available".into())),
            ("target_version", Value::String("1.2.3".into())),
            ("cache_hit", Value::Bool(false)),
        ]),
        event::UPDATE_APPLY_STARTED => bounded_properties(&[
            ("target_version", Value::String("1.2.3".into())),
            ("daemon_was_running", Value::Bool(false)),
        ]),
        event::UPDATE_APPLY_COMPLETED => bounded_properties(&[
            ("target_version", Value::String("1.2.3".into())),
            ("outcome", Value::String("installed".into())),
            ("failure_class", Value::String("none".into())),
            ("daemon_was_running", Value::Bool(false)),
            ("duration_bucket", Value::String("2s_9_999ms".into())),
        ]),
        _ => Map::new(),
    };
    let transport = match event_name {
        event::MCP_SESSION_STARTED
        | event::MCP_TOOL_COMPLETED
        | event::MCP_STARTUP_COMPLETED
        | event::AGENT_SESSION_STARTED
        | event::AGENT_SESSION_ENDED => Transport::McpStdio,
        event::SERVE_START_LEGACY
        | event::PERMISSIONS_GATE_STARTED
        | event::PERMISSIONS_GATE_DISMISSED
        | event::PERMISSIONS_GATE_COMPLETED => Transport::Daemon,
        _ => Transport::Cli,
    };
    Ok(build_payload(event_name, &properties, &identity, transport))
}

/// Record daemon startup in the local daily rollup.
pub fn capture_start(event_name: &'static str, transport: Transport) {
    if event_name != event::SERVE_START_LEGACY {
        return;
    }
    record_rollup(transport, |counts| {
        counts.serve_starts = counts.serve_starts.saturating_add(1);
        increment_bounded_map(&mut counts.transports, transport.as_str(), 1);
    });
}

pub fn register_stdio_observer() {
    let _ = cua_driver_core::server::set_stdio_observer(Arc::new(TelemetryObserver));
    let _ = cua_driver_core::session::set_session_observer(Arc::new(TelemetryObserver));
}

fn execution_mode() -> &'static str {
    if cua_driver_core::is_embedded_sentinel(
        crate::env_vars::var_os(cua_driver_core::EMBEDDED_ENV).as_deref(),
    ) {
        "embedded"
    } else {
        "standalone"
    }
}

struct TelemetryObserver;

impl cua_driver_core::server::StdioObserver for TelemetryObserver {
    fn on_session_started(&self, metadata: cua_driver_core::protocol::InitializeMetadata) {
        capture_mcp_session_started(metadata, Transport::McpStdio);
    }

    fn on_tool_completed(&self, outcome: cua_driver_core::server::ToolCompletionObservation) {
        capture_tool_completed(outcome, Transport::McpStdio);
    }
}

const MAX_TRACKED_AGENT_SESSIONS: usize = 256;
static AGENT_SESSIONS: OnceLock<Mutex<HashMap<String, AgentSessionState>>> = OnceLock::new();

struct AgentSessionState {
    #[cfg(test)]
    started: std::time::Instant,
    entry_transport: Transport,
    #[cfg(test)]
    client_kind: cua_driver_core::session::SessionClientKind,
    #[cfg(test)]
    transport_bits: u8,
    #[cfg(test)]
    tool_count: u64,
    #[cfg(test)]
    computer_action_count: u64,
    #[cfg(test)]
    error_count: u64,
    #[cfg(test)]
    browser_refusal_count: u64,
    #[cfg(test)]
    had_successful_tool: bool,
    #[cfg(test)]
    had_successful_computer_action: bool,
    used_browser: bool,
    used_cursor_tools: bool,
    used_recording: bool,
    used_config_write: bool,
    used_window_modality: bool,
    used_desktop_modality: bool,
}

impl AgentSessionState {
    fn new(
        entry_transport: Transport,
        #[cfg_attr(not(test), allow(unused_variables))]
        client_kind: cua_driver_core::session::SessionClientKind,
    ) -> Self {
        Self {
            #[cfg(test)]
            started: std::time::Instant::now(),
            entry_transport,
            #[cfg(test)]
            client_kind,
            #[cfg(test)]
            transport_bits: transport_bit(entry_transport),
            #[cfg(test)]
            tool_count: 0,
            #[cfg(test)]
            computer_action_count: 0,
            #[cfg(test)]
            error_count: 0,
            #[cfg(test)]
            browser_refusal_count: 0,
            #[cfg(test)]
            had_successful_tool: false,
            #[cfg(test)]
            had_successful_computer_action: false,
            used_browser: false,
            used_cursor_tools: false,
            used_recording: false,
            used_config_write: false,
            used_window_modality: false,
            used_desktop_modality: false,
        }
    }

    fn observe(
        &mut self,
        #[cfg_attr(not(test), allow(unused_variables))] transport: Transport,
        #[cfg_attr(not(test), allow(unused_variables))] computer_action: bool,
        capture_modality: Option<cua_driver_core::session::CaptureModality>,
        outcome: &cua_driver_core::server::ToolCompletionObservation,
    ) {
        #[cfg(test)]
        {
            self.transport_bits |= transport_bit(transport);
        }
        self.used_window_modality |= matches!(
            capture_modality,
            Some(cua_driver_core::session::CaptureModality::Window)
        );
        self.used_desktop_modality |= matches!(
            capture_modality,
            Some(cua_driver_core::session::CaptureModality::Desktop)
        );
        let tool_name = outcome.tool_name.as_str();
        if matches!(tool_name, "start_session" | "end_session") {
            return;
        }
        let used_browser = matches!(
            tool_name,
            "get_browser_state" | "browser_prepare" | "browser_cdp"
        );
        #[cfg(test)]
        {
            let refused = outcome.refusal_code.is_refusal();
            let completed_computer_action = computer_action && !refused;
            self.tool_count = self.tool_count.saturating_add(1);
            self.computer_action_count = self
                .computer_action_count
                .saturating_add(u64::from(completed_computer_action));
            self.error_count = self.error_count.saturating_add(u64::from(!outcome.success));
            self.browser_refusal_count = self
                .browser_refusal_count
                .saturating_add(u64::from(used_browser && refused));
            self.had_successful_tool |= outcome.success;
            self.had_successful_computer_action |= outcome.success && completed_computer_action;
        }
        self.used_browser |= used_browser;
        self.used_cursor_tools |=
            matches!(tool_name, "set_agent_cursor" | "get_agent_cursor_state");
        self.used_recording |= matches!(tool_name, "start_recording" | "stop_recording");
        self.used_config_write |= tool_name == "set_config";
    }

    #[cfg(test)]
    fn ended_properties(
        &self,
        reason: cua_driver_core::session::SessionEndReason,
        cursor: Option<cua_driver_core::session::CursorOutcomeObservation>,
    ) -> Map<String, Value> {
        use cua_driver_core::session::{CursorThemeCategory, SessionEndReason};
        let end_reason = match reason {
            SessionEndReason::Explicit => "explicit",
            SessionEndReason::IdleTimeout => "idle_timeout",
            SessionEndReason::ProcessExit => "process_exit",
            SessionEndReason::Unknown => "unknown",
        };
        let cursor = cursor.unwrap_or(cua_driver_core::session::CursorOutcomeObservation {
            observed: false,
            enabled: false,
            visible: false,
            theme: CursorThemeCategory::Unknown,
            motion_customized: false,
            active_cursor_count: 0,
        });
        let cursor_theme = match cursor.theme {
            CursorThemeCategory::Default => "default",
            CursorThemeCategory::Custom => "custom",
            CursorThemeCategory::Unknown => "unknown",
        };
        bounded_properties(&[
            ("end_reason", Value::String(end_reason.into())),
            (
                "duration_bucket",
                Value::String(agent_session_duration_bucket(self.started.elapsed()).into()),
            ),
            (
                "tool_count_bucket",
                Value::String(agent_session_count_bucket(self.tool_count).into()),
            ),
            (
                "computer_action_count_bucket",
                Value::String(agent_session_count_bucket(self.computer_action_count).into()),
            ),
            (
                "error_count_bucket",
                Value::String(agent_session_error_bucket(self.error_count).into()),
            ),
            (
                "browser_refusal_count_bucket",
                Value::String(agent_session_error_bucket(self.browser_refusal_count).into()),
            ),
            ("had_successful_tool", Value::Bool(self.had_successful_tool)),
            (
                "had_successful_computer_action",
                Value::Bool(self.had_successful_computer_action),
            ),
            ("used_browser", Value::Bool(self.used_browser)),
            ("used_cursor_tools", Value::Bool(self.used_cursor_tools)),
            ("used_recording", Value::Bool(self.used_recording)),
            ("used_config_write", Value::Bool(self.used_config_write)),
            (
                "used_window_modality",
                Value::Bool(self.used_window_modality),
            ),
            (
                "used_desktop_modality",
                Value::Bool(self.used_desktop_modality),
            ),
            ("cursor_outcome_observed", Value::Bool(cursor.observed)),
            ("cursor_overlay_enabled_at_end", Value::Bool(cursor.enabled)),
            ("cursor_theme", Value::String(cursor_theme.into())),
            (
                "cursor_motion_customized",
                Value::Bool(cursor.motion_customized),
            ),
            (
                "multi_cursor_bucket",
                Value::String(cursor_count_bucket(cursor.active_cursor_count).into()),
            ),
            (
                "observed_multiple_transports",
                Value::Bool(self.transport_bits.count_ones() > 1),
            ),
            (
                "client_kind",
                Value::String(self.client_kind.as_str().into()),
            ),
            ("execution_mode", Value::String(execution_mode().into())),
        ])
    }
}

#[cfg(test)]
fn transport_bit(transport: Transport) -> u8 {
    match transport {
        Transport::Cli => 1,
        Transport::Daemon => 2,
        Transport::McpStdio => 4,
        Transport::McpHttp => 8,
    }
}

fn session_transport(transport: cua_driver_core::session::SessionTransport) -> Transport {
    match transport {
        cua_driver_core::session::SessionTransport::Cli => Transport::Cli,
        cua_driver_core::session::SessionTransport::Daemon => Transport::Daemon,
        cua_driver_core::session::SessionTransport::McpStdio => Transport::McpStdio,
        cua_driver_core::session::SessionTransport::McpHttp => Transport::McpHttp,
    }
}

#[cfg(test)]
fn cursor_count_bucket(count: usize) -> &'static str {
    match count {
        0 | 1 => "1",
        2 => "2",
        3..=5 => "3_5",
        _ => "gte_6",
    }
}

#[cfg(test)]
fn agent_session_duration_bucket(duration: Duration) -> &'static str {
    match duration.as_secs() {
        0..=9 => "lt_10s",
        10..=59 => "10_59s",
        60..=299 => "1_4min",
        300..=1799 => "5_29min",
        _ => "gte_30min",
    }
}

#[cfg(test)]
fn agent_session_count_bucket(count: u64) -> &'static str {
    match count {
        0 => "0",
        1..=4 => "1_4",
        5..=19 => "5_19",
        20..=99 => "20_99",
        _ => "gte_100",
    }
}

#[cfg(test)]
fn agent_session_error_bucket(count: u64) -> &'static str {
    match count {
        0 => "0",
        1 => "1",
        2..=4 => "2_4",
        _ => "gte_5",
    }
}

impl cua_driver_core::session::SessionObserver for TelemetryObserver {
    fn on_session_started(
        &self,
        session_id: &str,
        observation: cua_driver_core::session::SessionStartObservation,
    ) {
        let sessions = AGENT_SESSIONS.get_or_init(|| Mutex::new(HashMap::new()));
        if !is_enabled() {
            sessions.lock().unwrap().remove(session_id);
            return;
        }
        let transport = session_transport(observation.transport);
        {
            let mut sessions = sessions.lock().unwrap();
            if let Some(existing) = sessions.get_mut(session_id) {
                #[cfg(test)]
                {
                    existing.transport_bits |= transport_bit(transport);
                }
                #[cfg(not(test))]
                let _ = existing;
                return;
            }
            if sessions.len() >= MAX_TRACKED_AGENT_SESSIONS {
                return;
            }
            sessions.insert(
                session_id.to_owned(),
                AgentSessionState::new(transport, observation.client_kind),
            );
        }
        let is_explicit = matches!(
            observation.declaration,
            cua_driver_core::session::SessionDeclaration::StartSession
        );
        record_rollup(transport, |counts| {
            counts.sessions_started = counts.sessions_started.saturating_add(1);
            if is_explicit {
                counts.sessions_explicit = counts.sessions_explicit.saturating_add(1);
            } else {
                counts.sessions_implicit = counts.sessions_implicit.saturating_add(1);
            }
            increment_bounded_map(&mut counts.transports, transport.as_str(), 1);
        });
    }

    fn on_tool_completed(
        &self,
        session_id: &str,
        transport: cua_driver_core::session::SessionTransport,
        computer_action: bool,
        capture_modality: Option<cua_driver_core::session::CaptureModality>,
        outcome: &cua_driver_core::server::ToolCompletionObservation,
    ) {
        let sessions = AGENT_SESSIONS.get_or_init(|| Mutex::new(HashMap::new()));
        let mut sessions = sessions.lock().unwrap();
        if !is_enabled() {
            sessions.remove(session_id);
            return;
        }
        if let Some(state) = sessions.get_mut(session_id) {
            state.observe(
                session_transport(transport),
                computer_action,
                capture_modality,
                outcome,
            );
        }
    }

    fn on_session_ended(
        &self,
        session_id: &str,
        _reason: cua_driver_core::session::SessionEndReason,
        _cursor: Option<cua_driver_core::session::CursorOutcomeObservation>,
    ) {
        let state = AGENT_SESSIONS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap()
            .remove(session_id);
        if !is_enabled() {
            return;
        }
        let Some(state) = state else {
            return;
        };
        record_rollup(state.entry_transport, |counts| {
            counts.sessions_ended = counts.sessions_ended.saturating_add(1);
            if state.used_window_modality {
                increment_bounded_map(&mut counts.modalities, "window", 1);
            }
            if state.used_desktop_modality {
                increment_bounded_map(&mut counts.modalities, "desktop", 1);
            }
            if state.used_browser {
                increment_bounded_map(&mut counts.modalities, "browser", 1);
            }
            if state.used_cursor_tools {
                increment_bounded_map(&mut counts.modalities, "cursor", 1);
            }
            if state.used_recording {
                increment_bounded_map(&mut counts.modalities, "recording", 1);
            }
            if state.used_config_write {
                increment_bounded_map(&mut counts.modalities, "config_write", 1);
            }
        });
    }
}

static MCP_SESSION_OBSERVED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn mcp_session_observation_key(transport: Transport, mcp_client: &str) -> String {
    match transport {
        Transport::McpHttp => format!("mcp_http:{mcp_client}"),
        _ => transport.as_str().to_owned(),
    }
}

pub(crate) fn capture_mcp_session_started(
    metadata: cua_driver_core::protocol::InitializeMetadata,
    transport: Transport,
) {
    if !is_enabled() {
        return;
    }
    let mcp_client = normalize_client(metadata.client_name.as_deref());
    let observation_key = mcp_session_observation_key(transport, &mcp_client);
    let observed = MCP_SESSION_OBSERVED.get_or_init(|| Mutex::new(HashSet::new()));
    if !observed.lock().unwrap().insert(observation_key) {
        return;
    }
    record_rollup(transport, |counts| {
        counts.mcp_sessions_started = counts.mcp_sessions_started.saturating_add(1);
        increment_bounded_map(&mut counts.mcp_clients, &mcp_client, 1);
        increment_bounded_map(&mut counts.transports, transport.as_str(), 1);
    });
}

pub(crate) fn capture_tool_completed(
    outcome: cua_driver_core::server::ToolCompletionObservation,
    transport: Transport,
) {
    use cua_driver_core::server::ToolErrorClass;
    if !is_enabled() {
        return;
    }
    let tool_name = if matches!(
        outcome.error_class,
        ToolErrorClass::UnknownTool | ToolErrorClass::InvalidParams
    ) {
        "other".to_owned()
    } else {
        fixed_tool_name(&outcome.tool_name)
    };
    let completed_computer_action = outcome.computer_action && !outcome.refusal_code.is_refusal();
    let is_error = !outcome.success;
    record_rollup(transport, |counts| {
        counts.tool_calls_total = counts.tool_calls_total.saturating_add(1);
        if is_error {
            counts.tool_errors_total = counts.tool_errors_total.saturating_add(1);
        }
        if completed_computer_action {
            counts.computer_actions_total = counts.computer_actions_total.saturating_add(1);
        }
        increment_bounded_map(&mut counts.tool_calls, &tool_name, 1);
        increment_bounded_map(&mut counts.transports, transport.as_str(), 1);
    });
}

#[cfg(test)]
fn tool_completion_properties(
    outcome: cua_driver_core::server::ToolCompletionObservation,
) -> Map<String, Value> {
    use cua_driver_core::server::{DurationBucket, OutputSizeBucket, OutputType, ToolErrorClass};
    let tool_name = if matches!(
        outcome.error_class,
        ToolErrorClass::UnknownTool | ToolErrorClass::InvalidParams
    ) {
        "other".to_owned()
    } else {
        // Re-checked against the compile-time registry, as on the CLI
        // path: an extension or dynamically named tool is `other`.
        fixed_tool_name(&outcome.tool_name)
    };
    let error_class = match outcome.error_class {
        ToolErrorClass::None => "none",
        ToolErrorClass::InvalidParams => "invalid_params",
        ToolErrorClass::UnknownTool => "unknown_tool",
        ToolErrorClass::PermissionDenied => "permission_denied",
        ToolErrorClass::BackgroundUnavailable => "background_unavailable",
        ToolErrorClass::TransportError => "transport_error",
        // Every other class is a closed, content-free label owned by core.
        other => other.as_str(),
    };
    let duration_bucket = match outcome.duration_bucket {
        DurationBucket::Under10Ms => "lt_10ms",
        DurationBucket::Ms10To49 => "10_49ms",
        DurationBucket::Ms50To249 => "50_249ms",
        DurationBucket::Ms250To999 => "250_999ms",
        DurationBucket::Ms1000To4999 => "1_4s",
        DurationBucket::Ms5000OrMore => "gte_5s",
    };
    let output_type = match outcome.output_type {
        OutputType::Empty => "empty",
        OutputType::Text => "text",
        OutputType::Image => "image",
        OutputType::Mixed => "mixed",
        OutputType::Unknown => "unknown",
    };
    let output_size_bucket = match outcome.output_size_bucket {
        OutputSizeBucket::Empty => "0",
        OutputSizeBucket::Under1KiB => "lt_1kib",
        OutputSizeBucket::KiB1To9 => "1_9kib",
        OutputSizeBucket::KiB10To99 => "10_99kib",
        OutputSizeBucket::KiB100To1023 => "100_1023kib",
        OutputSizeBucket::MiB1OrMore => "gte_1mib",
    };
    bounded_properties(&[
        ("tool_name", Value::String(tool_name)),
        (
            "operation",
            Value::String(outcome.operation.as_str().into()),
        ),
        ("computer_action", Value::Bool(outcome.computer_action)),
        ("success", Value::Bool(outcome.success)),
        ("error_class", Value::String(error_class.into())),
        (
            "refusal_code",
            Value::String(outcome.refusal_code.as_str().into()),
        ),
        ("duration_bucket", Value::String(duration_bucket.into())),
        ("output_type", Value::String(output_type.into())),
        (
            "output_size_bucket",
            Value::String(output_size_bucket.into()),
        ),
    ])
}

pub(crate) fn capture_mcp_startup_completed(
    _path: &'static str,
    _daemon: &'static str,
    success: bool,
    _reason: &'static str,
    _elapsed: Duration,
) {
    record_rollup(Transport::McpStdio, |counts| {
        counts.mcp_startups_total = counts.mcp_startups_total.saturating_add(1);
        if !success {
            counts.mcp_startup_errors = counts.mcp_startup_errors.saturating_add(1);
        }
    });
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn capture_permissions_gate_completed(
    missing_accessibility: bool,
    missing_screen_recording: bool,
    panel_shown: bool,
    dismissed: bool,
    resolution: &'static str,
    elapsed: Duration,
) {
    let resolution = match resolution {
        "granted" => "granted",
        "dismissed_then_granted" => "dismissed_then_granted",
        "timeout" => "timeout",
        _ => "unknown",
    };
    capture_bounded(
        event::PERMISSIONS_GATE_COMPLETED,
        bounded_properties(&[
            ("missing_accessibility", Value::Bool(missing_accessibility)),
            (
                "missing_screen_recording",
                Value::Bool(missing_screen_recording),
            ),
            ("panel_shown", Value::Bool(panel_shown)),
            ("dismissed", Value::Bool(dismissed)),
            ("resolution", Value::String(resolution.into())),
            (
                "duration_bucket",
                Value::String(duration_bucket(elapsed).into()),
            ),
        ]),
        Transport::Daemon,
    );
}

#[cfg(any(target_os = "macos", test))]
pub(crate) const fn permissions_gate_resolution(
    gate_failed: bool,
    dismissed: bool,
) -> &'static str {
    if gate_failed {
        "timeout"
    } else if dismissed {
        "dismissed_then_granted"
    } else {
        "granted"
    }
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn capture_permissions_gate_started(
    missing_accessibility: bool,
    missing_screen_recording: bool,
) {
    capture_bounded(
        event::PERMISSIONS_GATE_STARTED,
        bounded_properties(&[
            ("missing_accessibility", Value::Bool(missing_accessibility)),
            (
                "missing_screen_recording",
                Value::Bool(missing_screen_recording),
            ),
        ]),
        Transport::Daemon,
    );
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn capture_permissions_gate_dismissed(
    missing_accessibility: bool,
    missing_screen_recording: bool,
    elapsed: Duration,
) {
    capture_bounded(
        event::PERMISSIONS_GATE_DISMISSED,
        bounded_properties(&[
            ("missing_accessibility", Value::Bool(missing_accessibility)),
            (
                "missing_screen_recording",
                Value::Bool(missing_screen_recording),
            ),
            (
                "duration_bucket",
                Value::String(duration_bucket(elapsed).into()),
            ),
        ]),
        Transport::Daemon,
    );
}

fn normalize_client(value: Option<&str>) -> String {
    let normalized = value.unwrap_or("").trim().to_ascii_lowercase();
    for (needle, canonical) in [
        ("claude", "claude_code"),
        ("codex", "codex"),
        ("cursor", "cursor"),
        ("windsurf", "windsurf"),
        ("vscode", "vscode"),
        ("visual studio code", "vscode"),
        ("zed", "zed"),
        ("openclaw", "openclaw"),
        ("opencode", "opencode"),
        ("hermes", "hermes"),
    ] {
        if normalized.contains(needle) {
            return canonical.into();
        }
    }
    if normalized == "pi" || normalized.starts_with("pi/") || normalized.starts_with("pi ") {
        return "pi".into();
    }
    if normalized.is_empty() {
        "unknown".into()
    } else {
        "other".into()
    }
}

#[cfg(test)]
fn normalize_model(value: Option<&str>) -> String {
    let raw = value.unwrap_or("").trim().to_ascii_lowercase();
    if raw.is_empty() {
        return "unknown".into();
    }
    let category = if raw.starts_with("claude-") {
        if raw.contains("opus") {
            "claude_opus"
        } else if raw.contains("sonnet") {
            "claude_sonnet"
        } else if raw.contains("haiku") {
            "claude_haiku"
        } else {
            "claude_other"
        }
    } else if raw.starts_with("gpt-5") {
        "gpt_5"
    } else if raw.starts_with("gpt-4.1") {
        "gpt_4_1"
    } else if raw.starts_with("gpt-4o") {
        "gpt_4o"
    } else if raw.starts_with("gpt-4") {
        "gpt_4"
    } else if raw == "o1" || raw.starts_with("o1-") {
        "openai_o1"
    } else if raw == "o3" || raw.starts_with("o3-") {
        "openai_o3"
    } else if raw == "o4" || raw.starts_with("o4-") {
        "openai_o4"
    } else if raw.starts_with("gemini-") {
        if raw.contains("flash") {
            "gemini_flash"
        } else if raw.contains("pro") {
            "gemini_pro"
        } else {
            "gemini_other"
        }
    } else if raw.starts_with("nova-") {
        "amazon_nova"
    } else if raw.starts_with("phi-") {
        "microsoft_phi"
    } else {
        "custom"
    };
    category.into()
}

pub fn ensure_first_run_registration() {
    if !is_enabled() || lifecycle_is_current() || lifecycle_retry_deferred() {
        return;
    }
    let Some(home) = telemetry_home_dir() else {
        return;
    };
    let Some(_lifecycle_lock) = try_lifecycle_lock(&home) else {
        return;
    };
    if !is_enabled() || lifecycle_retry_deferred() {
        return;
    }
    if lifecycle_is_current() {
        let _ = remove_file_if_exists(&home.join(TELEMETRY_INSTALL_CHANNEL_FILE_NAME));
        return;
    }
    eprintln!(
        "Cua Driver sends content-free product telemetry by default. Run `cua-driver telemetry disable` to stop it; `cua-driver telemetry status` shows the current setting."
    );
    capture_install_locked(&home, &mut post_to_posthog);
}

/// Run lifecycle delivery in a hidden worker before CLI parsing. The normal
/// process only spawns this worker, so a blackholed telemetry endpoint cannot
/// delay MCP initialization, daemon startup, or finite CLI commands.
pub(crate) fn run_lifecycle_worker_if_requested() -> bool {
    if !parse_env_bool(ENV_LIFECYCLE_WORKER).unwrap_or(false) {
        return false;
    }
    ensure_first_run_registration();
    true
}

fn spawn_detached_worker_with_args<S: AsRef<std::ffi::OsStr>>(
    executable: &Path,
    args: impl IntoIterator<Item = S>,
    envs: &[(&str, String)],
) -> std::io::Result<u32> {
    cua_driver_core::process::ManagedChild::builder()
        .detached()
        .spawn_with_env(
            executable,
            args,
            envs.iter().map(|(key, value)| (*key, value.as_str())),
        )
}

fn spawn_first_run_registration_worker_with_args<S: AsRef<std::ffi::OsStr>>(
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
    let persisted = get_or_create_install_id().is_some_and(|identity| identity.persisted);
    let has_budget = persisted && has_daily_budget_available(&home, current_epoch_secs());
    drop(lock);
    if !has_budget {
        return None;
    }
    eprintln!(
        "Cua Driver sends content-free product telemetry by default. Run `cua-driver telemetry disable` to stop it; `cua-driver telemetry status` shows the current setting."
    );
    spawn_detached_worker_with_args(executable, args, &[(ENV_LIFECYCLE_WORKER, "1".to_owned())])
        .ok()
}

pub(crate) fn spawn_first_run_registration_worker() {
    let Ok(executable) = std::env::current_exe() else {
        return;
    };
    let _ = spawn_first_run_registration_worker_with_args(
        &executable,
        std::iter::empty::<&std::ffi::OsStr>(),
    );
}

pub fn capture_install() {
    capture_install_with_poster(post_to_posthog);
}

fn capture_install_with_poster<F>(mut post: F)
where
    F: FnMut(&Value) -> Result<u16, String>,
{
    if !is_enabled() || lifecycle_retry_deferred() {
        return;
    }
    let Some(home) = telemetry_home_dir() else {
        return;
    };
    let Some(_lifecycle_lock) = try_lifecycle_lock(&home) else {
        return;
    };
    if !is_enabled() || lifecycle_is_current() || lifecycle_retry_deferred() {
        return;
    }
    capture_install_locked(&home, &mut post);
}

fn capture_install_locked<F>(home: &Path, post: &mut F)
where
    F: FnMut(&Value) -> Result<u16, String>,
{
    let Some(identity) = get_or_create_install_id() else {
        return;
    };
    capture_install_for_identity_locked(home, &identity, current_epoch_secs(), post);
}

fn capture_install_for_identity_locked<F>(
    home: &Path,
    identity: &InstallationIdentity,
    now: u64,
    post: &mut F,
) where
    F: FnMut(&Value) -> Result<u16, String>,
{
    // Never emit install registration or release events for ephemeral
    // (unpersisted) installation IDs.
    if !identity.persisted || !is_enabled() {
        return;
    }
    let channel = install_channel();
    let registration_marker = home.join(INSTALLATION_RECORDED_FILE_NAME);

    if !registration_marker.exists() {
        if !reserve_daily_budget(home, now) {
            return;
        }
        let payload = build_payload(
            event::INSTALLATION_REGISTERED,
            &lifecycle_properties(channel),
            identity,
            Transport::Cli,
        );
        if post_success(post, &payload, event::INSTALLATION_REGISTERED) {
            if write_marker(&registration_marker).is_err() {
                defer_lifecycle_retry(home);
                return;
            }
        } else {
            defer_lifecycle_retry(home);
            return;
        }
    }

    let version = release_version();
    let release_marker = release_marker_path_in(home, &version);
    if release_marker.exists() {
        return;
    }
    if !reserve_daily_budget(home, now) {
        return;
    }
    let payload = build_payload(
        event::RELEASE_INSTALLED,
        &lifecycle_properties(channel),
        identity,
        Transport::Cli,
    );
    if post_success(post, &payload, event::RELEASE_INSTALLED) {
        if write_marker(&release_marker).is_ok() {
            let _ = remove_file_if_exists(&home.join(TELEMETRY_RETRY_AFTER_FILE_NAME));
            let _ = remove_file_if_exists(&home.join(TELEMETRY_INSTALL_CHANNEL_FILE_NAME));
        } else {
            defer_lifecycle_retry(home);
        }
    } else {
        defer_lifecycle_retry(home);
    }
}

fn lifecycle_is_current() -> bool {
    let registered = marker_path(INSTALLATION_RECORDED_FILE_NAME).is_some_and(|path| path.exists());
    let release = release_marker_path(&release_version()).is_some_and(|path| path.exists());
    registered && release
}

fn lifecycle_retry_deferred() -> bool {
    let Some(path) = marker_path(TELEMETRY_RETRY_AFTER_FILE_NAME) else {
        return false;
    };
    let Some(retry_after) = std::fs::read_to_string(path)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
    else {
        return false;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(retry_after);
    retry_after > now && retry_after.saturating_sub(now) <= LIFECYCLE_RETRY_BACKOFF_SECS
}

fn defer_lifecycle_retry(home: &Path) {
    let retry_after = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| {
            duration
                .as_secs()
                .saturating_add(LIFECYCLE_RETRY_BACKOFF_SECS)
        });
    if let Ok(retry_after) = retry_after {
        let _ = std::fs::write(
            home.join(TELEMETRY_RETRY_AFTER_FILE_NAME),
            retry_after.to_string(),
        );
    }
}

fn post_success<F>(post: &mut F, payload: &Value, event_name: &str) -> bool
where
    F: FnMut(&Value) -> Result<u16, String>,
{
    match post(payload) {
        Ok(status) if (200..300).contains(&status) => true,
        Ok(status) => {
            debug_log(format_args!(
                "{event_name} returned {status}; marker not written"
            ));
            false
        }
        Err(error) => {
            debug_log(format_args!(
                "{event_name} failed: {error}; marker not written"
            ));
            false
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct RollupCounts {
    #[serde(default)]
    cli_commands_total: u64,
    #[serde(default)]
    cli_errors_total: u64,
    #[serde(default)]
    cli_commands: BTreeMap<String, u64>,
    #[serde(default)]
    tool_calls_total: u64,
    #[serde(default)]
    tool_errors_total: u64,
    #[serde(default)]
    computer_actions_total: u64,
    #[serde(default)]
    tool_calls: BTreeMap<String, u64>,
    #[serde(default)]
    transports: BTreeMap<String, u64>,
    #[serde(default)]
    modalities: BTreeMap<String, u64>,
    #[serde(default)]
    sessions_started: u64,
    #[serde(default)]
    sessions_ended: u64,
    #[serde(default)]
    sessions_explicit: u64,
    #[serde(default)]
    sessions_implicit: u64,
    #[serde(default)]
    mcp_sessions_started: u64,
    #[serde(default)]
    mcp_clients: BTreeMap<String, u64>,
    #[serde(default)]
    mcp_startups_total: u64,
    #[serde(default)]
    mcp_startup_errors: u64,
    #[serde(default)]
    serve_starts: u64,
    #[serde(default)]
    update_checks_total: u64,
    #[serde(default)]
    update_checks_available: u64,
    #[serde(default)]
    update_checks_unavailable: u64,
}

impl RollupCounts {
    fn is_empty(&self) -> bool {
        self.cli_commands_total == 0
            && self.cli_errors_total == 0
            && self.cli_commands.is_empty()
            && self.tool_calls_total == 0
            && self.tool_errors_total == 0
            && self.computer_actions_total == 0
            && self.tool_calls.is_empty()
            && self.transports.is_empty()
            && self.modalities.is_empty()
            && self.sessions_started == 0
            && self.sessions_ended == 0
            && self.sessions_explicit == 0
            && self.sessions_implicit == 0
            && self.mcp_sessions_started == 0
            && self.mcp_clients.is_empty()
            && self.mcp_startups_total == 0
            && self.mcp_startup_errors == 0
            && self.serve_starts == 0
            && self.update_checks_total == 0
            && self.update_checks_available == 0
            && self.update_checks_unavailable == 0
    }

    fn subtract_from(&mut self, flushed: &Self) {
        let Self {
            cli_commands_total,
            cli_errors_total,
            cli_commands,
            tool_calls_total,
            tool_errors_total,
            computer_actions_total,
            tool_calls,
            transports,
            modalities,
            sessions_started,
            sessions_ended,
            sessions_explicit,
            sessions_implicit,
            mcp_sessions_started,
            mcp_clients,
            mcp_startups_total,
            mcp_startup_errors,
            serve_starts,
            update_checks_total,
            update_checks_available,
            update_checks_unavailable,
        } = flushed;
        self.cli_commands_total = self.cli_commands_total.saturating_sub(*cli_commands_total);
        self.cli_errors_total = self.cli_errors_total.saturating_sub(*cli_errors_total);
        subtract_bounded_map(&mut self.cli_commands, cli_commands);
        self.tool_calls_total = self.tool_calls_total.saturating_sub(*tool_calls_total);
        self.tool_errors_total = self.tool_errors_total.saturating_sub(*tool_errors_total);
        self.computer_actions_total = self
            .computer_actions_total
            .saturating_sub(*computer_actions_total);
        subtract_bounded_map(&mut self.tool_calls, tool_calls);
        subtract_bounded_map(&mut self.transports, transports);
        subtract_bounded_map(&mut self.modalities, modalities);
        self.sessions_started = self.sessions_started.saturating_sub(*sessions_started);
        self.sessions_ended = self.sessions_ended.saturating_sub(*sessions_ended);
        self.sessions_explicit = self.sessions_explicit.saturating_sub(*sessions_explicit);
        self.sessions_implicit = self.sessions_implicit.saturating_sub(*sessions_implicit);
        self.mcp_sessions_started = self
            .mcp_sessions_started
            .saturating_sub(*mcp_sessions_started);
        subtract_bounded_map(&mut self.mcp_clients, mcp_clients);
        self.mcp_startups_total = self.mcp_startups_total.saturating_sub(*mcp_startups_total);
        self.mcp_startup_errors = self.mcp_startup_errors.saturating_sub(*mcp_startup_errors);
        self.serve_starts = self.serve_starts.saturating_sub(*serve_starts);
        self.update_checks_total = self
            .update_checks_total
            .saturating_sub(*update_checks_total);
        self.update_checks_available = self
            .update_checks_available
            .saturating_sub(*update_checks_available);
        self.update_checks_unavailable = self
            .update_checks_unavailable
            .saturating_sub(*update_checks_unavailable);
    }

    fn clamp_maps(&mut self) {
        let Self {
            cli_commands,
            tool_calls,
            transports,
            modalities,
            mcp_clients,
            cli_commands_total: _,
            cli_errors_total: _,
            tool_calls_total: _,
            tool_errors_total: _,
            computer_actions_total: _,
            sessions_started: _,
            sessions_ended: _,
            sessions_explicit: _,
            sessions_implicit: _,
            mcp_sessions_started: _,
            mcp_startups_total: _,
            mcp_startup_errors: _,
            serve_starts: _,
            update_checks_total: _,
            update_checks_available: _,
            update_checks_unavailable: _,
        } = self;
        clamp_bounded_map(cli_commands);
        clamp_bounded_map(tool_calls);
        clamp_bounded_map(transports);
        clamp_bounded_map(modalities);
        clamp_bounded_map(mcp_clients);
    }
}

fn default_rollup_version() -> u32 {
    ROLLUP_STATE_VERSION
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct DailyRollupState {
    #[serde(default = "default_rollup_version")]
    version: u32,
    #[serde(default)]
    window_started_epoch_secs: Option<u64>,
    #[serde(default)]
    last_flush_epoch_secs: Option<u64>,
    #[serde(default)]
    last_flush_attempt_epoch_secs: Option<u64>,
    #[serde(default)]
    budget_window_started_epoch_secs: Option<u64>,
    #[serde(default)]
    budget_events_sent: u32,
    #[serde(default)]
    counts: RollupCounts,
}

impl Default for DailyRollupState {
    fn default() -> Self {
        Self {
            version: ROLLUP_STATE_VERSION,
            window_started_epoch_secs: None,
            last_flush_epoch_secs: None,
            last_flush_attempt_epoch_secs: None,
            budget_window_started_epoch_secs: None,
            budget_events_sent: 0,
            counts: RollupCounts::default(),
        }
    }
}

struct PendingRollupFlush {
    counts: RollupCounts,
    window_duration_secs: u64,
}

impl DailyRollupState {
    fn refresh_budget_window(&mut self, now: u64) {
        match self.budget_window_started_epoch_secs {
            None => {
                self.budget_window_started_epoch_secs = Some(now);
                self.budget_events_sent = 0;
            }
            Some(started) if now.saturating_sub(started) >= DAILY_ROLLUP_INTERVAL_SECS => {
                self.budget_window_started_epoch_secs = Some(now);
                self.budget_events_sent = 0;
            }
            Some(_) => {}
        }
    }

    fn has_budget(&self, now: u64) -> bool {
        match self.budget_window_started_epoch_secs {
            None => true,
            Some(started) if now.saturating_sub(started) >= DAILY_ROLLUP_INTERVAL_SECS => true,
            Some(_) => self.budget_events_sent < DAILY_EVENT_CAP_PER_INSTALL,
        }
    }

    fn try_reserve_budget(&mut self, now: u64) -> bool {
        self.refresh_budget_window(now);
        if self.budget_events_sent >= DAILY_EVENT_CAP_PER_INSTALL {
            return false;
        }
        self.budget_events_sent += 1;
        true
    }

    fn flush_due(&self, now: u64) -> bool {
        if self.counts.is_empty() {
            return false;
        }
        let Some(window_started) = self.window_started_epoch_secs else {
            return false;
        };
        if now.saturating_sub(window_started) < DAILY_ROLLUP_INTERVAL_SECS {
            return false;
        }
        if let Some(last_flush) = self.last_flush_epoch_secs {
            if now.saturating_sub(last_flush) < DAILY_ROLLUP_INTERVAL_SECS {
                return false;
            }
        }
        if let Some(last_attempt) = self.last_flush_attempt_epoch_secs {
            if now >= last_attempt
                && now.saturating_sub(last_attempt) < DAILY_FLUSH_RETRY_BACKOFF_SECS
            {
                return false;
            }
            if last_attempt > now
                && last_attempt.saturating_sub(now) <= DAILY_FLUSH_RETRY_BACKOFF_SECS
            {
                return false;
            }
        }
        true
    }
}

fn increment_bounded_map(map: &mut BTreeMap<String, u64>, key: &str, delta: u64) {
    if delta == 0 {
        return;
    }
    if let Some(entry) = map.get_mut(key) {
        *entry = entry.saturating_add(delta);
        return;
    }
    // Reserve one slot for `"other"` so the map never exceeds MAX_ROLLUP_MAP_KEYS.
    let can_insert_key = if key == "other" || map.contains_key("other") {
        map.len() < MAX_ROLLUP_MAP_KEYS
    } else {
        map.len() + 1 < MAX_ROLLUP_MAP_KEYS
    };
    if can_insert_key {
        map.insert(key.to_owned(), delta);
    } else if map.len() >= MAX_ROLLUP_MAP_KEYS && !map.contains_key("other") {
        let mut overflow = delta;
        while map.len() >= MAX_ROLLUP_MAP_KEYS {
            if let Some((_, value)) = map.pop_last() {
                overflow = overflow.saturating_add(value);
            }
        }
        map.insert("other".to_owned(), overflow);
    } else {
        let entry = map.entry("other".to_owned()).or_insert(0);
        *entry = entry.saturating_add(delta);
    }
}

fn clamp_bounded_map(map: &mut BTreeMap<String, u64>) {
    let needs_clamp = map.len() > MAX_ROLLUP_MAP_KEYS
        || (map.len() == MAX_ROLLUP_MAP_KEYS && !map.contains_key("other"))
        || map.values().any(|value| *value == 0);
    if !needs_clamp {
        return;
    }
    let mut clamped = BTreeMap::new();
    for (key, value) in std::mem::take(map) {
        increment_bounded_map(&mut clamped, &key, value);
    }
    *map = clamped;
}

fn subtract_bounded_map(target: &mut BTreeMap<String, u64>, flushed: &BTreeMap<String, u64>) {
    for (key, amount) in flushed {
        if *amount == 0 {
            continue;
        }
        if let Some(entry) = target.get_mut(key) {
            *entry = entry.saturating_sub(*amount);
            if *entry == 0 {
                target.remove(key);
            }
        }
    }
}

fn load_rollup_state(home: &Path) -> Result<DailyRollupState, String> {
    use std::io::Read as _;

    let path = home.join(ROLLUP_FILE_NAME);
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = match options.open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DailyRollupState::default());
        }
        Err(error) => {
            return Err(format!("failed to open {}: {error}", path.display()));
        }
    };
    let metadata = file
        .metadata()
        .map_err(|error| format!("failed to inspect {}: {error}", path.display()))?;
    if is_symlink_or_reparse(&metadata) || !metadata.file_type().is_file() {
        return Err(format!(
            "refusing to read telemetry rollup from non-regular path {}",
            path.display()
        ));
    }
    if metadata.len() > MAX_ROLLUP_FILE_BYTES {
        return Err(format!(
            "refusing to read oversized telemetry rollup ({} bytes)",
            metadata.len()
        ));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_ROLLUP_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
    if bytes.len() as u64 > MAX_ROLLUP_FILE_BYTES {
        return Err(format!(
            "refusing to read oversized telemetry rollup (>{MAX_ROLLUP_FILE_BYTES} bytes)"
        ));
    }
    Ok(serde_json::from_slice::<DailyRollupState>(&bytes)
        .map(|mut state| {
            state.version = ROLLUP_STATE_VERSION;
            state.counts.clamp_maps();
            state
        })
        .unwrap_or_default())
}

#[cfg(test)]
fn read_rollup_state(home: &Path) -> DailyRollupState {
    load_rollup_state(home).unwrap_or_default()
}

fn write_rollup_state(home: &Path, state: &DailyRollupState) -> Result<(), String> {
    write_json_atomic(&home.join(ROLLUP_FILE_NAME), state)
}

fn try_lock_bounded(
    file: &File,
    timeout: Duration,
    interval: Duration,
) -> Result<bool, std::io::Error> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(true),
            Err(TryLockError::WouldBlock) => {
                let now = std::time::Instant::now();
                if now >= deadline {
                    return Ok(false);
                }
                std::thread::sleep((deadline - now).min(interval));
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
}

fn with_rollup_lock<R>(home: &Path, operation: impl FnOnce() -> R) -> Option<R> {
    let lock = match open_lock_file(home, ROLLUP_LOCK_FILE_NAME) {
        Ok(file) => file,
        Err(error) => {
            debug_log(format_args!("telemetry rollup lock unavailable: {error}"));
            return None;
        }
    };
    match try_lock_bounded(&lock, ROLLUP_LOCK_RETRY_TIMEOUT, ROLLUP_LOCK_RETRY_INTERVAL) {
        Ok(true) => Some(operation()),
        Ok(false) => {
            debug_log(format_args!("telemetry rollup lock busy; skipping update"));
            None
        }
        Err(error) => {
            debug_log(format_args!("failed to lock telemetry rollup: {error}"));
            None
        }
    }
}

fn has_daily_budget_available(home: &Path, now: u64) -> bool {
    with_rollup_lock(home, || {
        load_rollup_state(home).is_ok_and(|state| state.has_budget(now))
    })
    .unwrap_or(false)
}

fn reserve_daily_budget(home: &Path, now: u64) -> bool {
    with_rollup_lock(home, || {
        let mut state = match load_rollup_state(home) {
            Ok(state) => state,
            Err(error) => {
                debug_log(format_args!("failed to read telemetry budget: {error}"));
                return false;
            }
        };
        if !state.try_reserve_budget(now) {
            return false;
        }
        if let Err(error) = write_rollup_state(home, &state) {
            debug_log(format_args!("failed to persist telemetry budget: {error}"));
            return false;
        }
        true
    })
    .unwrap_or(false)
}

fn update_rollup_and_claim_flush(
    home: &Path,
    now: u64,
    mutate: impl FnOnce(&mut RollupCounts),
) -> Option<PendingRollupFlush> {
    with_rollup_lock(home, || {
        let mut state = match load_rollup_state(home) {
            Ok(state) => state,
            Err(error) => {
                debug_log(format_args!("failed to read telemetry rollup: {error}"));
                return None;
            }
        };
        mutate(&mut state.counts);
        if state.window_started_epoch_secs.is_none() && !state.counts.is_empty() {
            state.window_started_epoch_secs = Some(now);
        }
        // Keep counts and last_flush_epoch_secs intact until HTTP 2xx confirms
        // delivery so cli::exit or shutdown timeouts never drop accumulated data.
        let pending = if state.flush_due(now) && state.try_reserve_budget(now) {
            let window_duration_secs = state
                .window_started_epoch_secs
                .map_or(0, |started| now.saturating_sub(started));
            state.last_flush_attempt_epoch_secs = Some(now);
            Some(PendingRollupFlush {
                counts: state.counts.clone(),
                window_duration_secs,
            })
        } else {
            None
        };
        if let Err(error) = write_rollup_state(home, &state) {
            debug_log(format_args!("failed to persist telemetry rollup: {error}"));
            return None;
        }
        pending
    })
    .flatten()
}

fn commit_rollup_flush(home: &Path, pending: &PendingRollupFlush, attempt_now: u64) {
    let _ = with_rollup_lock(home, || {
        let mut state = match load_rollup_state(home) {
            Ok(state) => state,
            Err(error) => {
                debug_log(format_args!(
                    "failed to read telemetry rollup after delivery: {error}"
                ));
                return;
            }
        };
        // Ignore stale or duplicate confirmations (for example after reset-id
        // or after a later retry attempt claimed a superset of counts).
        if state.last_flush_attempt_epoch_secs != Some(attempt_now) {
            return;
        }
        state.counts.subtract_from(&pending.counts);
        state.last_flush_epoch_secs = Some(attempt_now);
        state.last_flush_attempt_epoch_secs = None;
        state.window_started_epoch_secs = if state.counts.is_empty() {
            None
        } else {
            Some(attempt_now)
        };
        if let Err(error) = write_rollup_state(home, &state) {
            debug_log(format_args!(
                "failed to commit telemetry rollup after delivery: {error}"
            ));
        }
    });
}

fn map_to_json(map: &BTreeMap<String, u64>) -> Value {
    let object = map
        .iter()
        .map(|(key, value)| (key.clone(), Value::from(*value)))
        .collect();
    Value::Object(object)
}

fn daily_summary_properties(
    counts: &RollupCounts,
    window_duration_secs: u64,
) -> Map<String, Value> {
    bounded_properties(&[
        ("window_duration_secs", Value::from(window_duration_secs)),
        ("cli_commands_total", Value::from(counts.cli_commands_total)),
        ("cli_errors_total", Value::from(counts.cli_errors_total)),
        ("cli_commands", map_to_json(&counts.cli_commands)),
        ("tool_calls_total", Value::from(counts.tool_calls_total)),
        ("tool_errors_total", Value::from(counts.tool_errors_total)),
        (
            "computer_actions_total",
            Value::from(counts.computer_actions_total),
        ),
        ("tool_calls", map_to_json(&counts.tool_calls)),
        ("transports", map_to_json(&counts.transports)),
        ("modalities", map_to_json(&counts.modalities)),
        ("sessions_started", Value::from(counts.sessions_started)),
        ("sessions_ended", Value::from(counts.sessions_ended)),
        ("sessions_explicit", Value::from(counts.sessions_explicit)),
        ("sessions_implicit", Value::from(counts.sessions_implicit)),
        (
            "mcp_sessions_started",
            Value::from(counts.mcp_sessions_started),
        ),
        ("mcp_clients", map_to_json(&counts.mcp_clients)),
        ("mcp_startups_total", Value::from(counts.mcp_startups_total)),
        ("mcp_startup_errors", Value::from(counts.mcp_startup_errors)),
        ("serve_starts", Value::from(counts.serve_starts)),
        (
            "update_checks_total",
            Value::from(counts.update_checks_total),
        ),
        (
            "update_checks_available",
            Value::from(counts.update_checks_available),
        ),
        (
            "update_checks_unavailable",
            Value::from(counts.update_checks_unavailable),
        ),
        ("execution_mode", Value::String(execution_mode().into())),
    ])
}

fn record_rollup(transport: Transport, mutate: impl FnOnce(&mut RollupCounts)) {
    if !is_enabled() {
        return;
    }
    let Some(home) = telemetry_home_dir() else {
        return;
    };
    let Some(identity) = get_or_create_install_id() else {
        return;
    };
    if !identity.persisted {
        return;
    }
    let now = current_epoch_secs();
    let Some(pending) = update_rollup_and_claim_flush(&home, now, mutate) else {
        return;
    };
    let properties = daily_summary_properties(&pending.counts, pending.window_duration_secs);
    let payload = build_payload(event::DAILY_SUMMARY, &properties, &identity, transport);
    spawn_rollup_payload(home, pending, now, payload);
}

#[cfg(test)]
fn record_rollup_for_identity_with<F, P>(
    home: &Path,
    identity: &InstallationIdentity,
    transport: Transport,
    now: u64,
    mutate: F,
    post: &mut P,
) -> bool
where
    F: FnOnce(&mut RollupCounts),
    P: FnMut(&Value) -> Result<u16, String>,
{
    if !is_enabled() || !identity.persisted {
        return false;
    }
    let Some(pending) = update_rollup_and_claim_flush(home, now, mutate) else {
        return false;
    };
    let properties = daily_summary_properties(&pending.counts, pending.window_duration_secs);
    let payload = build_payload(event::DAILY_SUMMARY, &properties, identity, transport);
    if post_success(post, &payload, event::DAILY_SUMMARY) {
        commit_rollup_flush(home, &pending, now);
        true
    } else {
        false
    }
}

fn current_epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn capture_bounded_with<F>(
    home: &Path,
    identity: &InstallationIdentity,
    event_name: &'static str,
    properties: Map<String, Value>,
    transport: Transport,
    now: u64,
    emit: F,
) -> bool
where
    F: FnOnce(&'static str, Value),
{
    if !is_enabled() || !identity.persisted {
        return false;
    }
    if !reserve_daily_budget(home, now) {
        return false;
    }
    let payload = build_payload(event_name, &properties, identity, transport);
    emit(event_name, payload);
    true
}

pub(crate) fn capture_bounded(
    event_name: &'static str,
    properties: Map<String, Value>,
    transport: Transport,
) {
    if !is_enabled() {
        return;
    }
    let Some(home) = telemetry_home_dir() else {
        return;
    };
    let Some(identity) = get_or_create_install_id() else {
        return;
    };
    capture_bounded_with(
        &home,
        &identity,
        event_name,
        properties,
        transport,
        current_epoch_secs(),
        spawn_payload,
    );
}

/// Record an update check in the local daily rollup without spawning a worker
/// process or issuing a per-check HTTP request.
pub(crate) fn capture_update_checked(
    _source: UpdateCheckSource,
    outcome: UpdateCheckOutcome,
    _target_version: Option<&str>,
    _cache_hit: bool,
) {
    record_rollup(Transport::Cli, |counts| {
        counts.update_checks_total = counts.update_checks_total.saturating_add(1);
        match outcome {
            UpdateCheckOutcome::Available => {
                counts.update_checks_available = counts.update_checks_available.saturating_add(1);
            }
            UpdateCheckOutcome::Unavailable => {
                counts.update_checks_unavailable =
                    counts.update_checks_unavailable.saturating_add(1);
            }
            UpdateCheckOutcome::UpToDate => {}
        }
    });
}

pub(crate) fn capture_update_apply_started(target_version: &str, daemon_was_running: bool) {
    let target_version =
        strict_release_version(target_version).unwrap_or_else(|| "unknown".to_owned());
    capture_bounded(
        event::UPDATE_APPLY_STARTED,
        bounded_properties(&[
            ("target_version", Value::String(target_version)),
            ("daemon_was_running", Value::Bool(daemon_was_running)),
        ]),
        Transport::Cli,
    );
}

pub(crate) fn capture_update_apply_completed(
    target_version: Option<&str>,
    outcome: UpdateApplyOutcome,
    failure_class: UpdateFailureClass,
    daemon_was_running: bool,
    elapsed: Duration,
) {
    let target_version = target_version
        .and_then(strict_release_version)
        .unwrap_or_else(|| "unknown".to_owned());
    capture_bounded(
        event::UPDATE_APPLY_COMPLETED,
        bounded_properties(&[
            ("target_version", Value::String(target_version)),
            ("outcome", Value::String(outcome.as_str().into())),
            (
                "failure_class",
                Value::String(failure_class.as_str().into()),
            ),
            ("daemon_was_running", Value::Bool(daemon_was_running)),
            (
                "duration_bucket",
                Value::String(duration_bucket(elapsed).into()),
            ),
        ]),
        Transport::Cli,
    );
}

/// Legacy worker env hook retained as an immediate no-op exit so a worker
/// spawned by an older binary during an in-flight upgrade exits cleanly
/// without entering MCP mode or sending a per-event request.
pub(crate) fn run_update_event_worker_if_requested() -> bool {
    parse_env_bool(ENV_UPDATE_EVENT_WORKER).unwrap_or(false)
}

/// Record a finite CLI command in the local daily rollup without spawning a
/// detached child process or issuing a per-call HTTP request.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_cli_completed(
    command: &'static str,
    _tool_name: Option<&str>,
    _computer_action: bool,
    _operation: &str,
    _client_kind: &str,
    exit_code: i32,
    _elapsed: Duration,
) {
    let command = fixed_cli_command(command);
    let is_error = exit_code != 0;
    record_rollup(Transport::Cli, |counts| {
        counts.cli_commands_total = counts.cli_commands_total.saturating_add(1);
        if is_error {
            counts.cli_errors_total = counts.cli_errors_total.saturating_add(1);
        }
        increment_bounded_map(&mut counts.cli_commands, command, 1);
        increment_bounded_map(&mut counts.transports, Transport::Cli.as_str(), 1);
    });
}

// An older launcher can still own this invocation's completion.
pub(crate) fn is_wrapped_cli_child() -> bool {
    parse_env_bool(ENV_CLI_WRAPPED_CHILD).unwrap_or(false)
}

/// Legacy worker env hook retained as an immediate no-op exit so a worker
/// spawned by an older binary during an in-flight upgrade exits cleanly
/// without entering MCP mode or sending a per-command request.
pub(crate) fn run_cli_completion_worker_if_requested() -> bool {
    parse_env_bool(ENV_CLI_COMPLETION_WORKER).unwrap_or(false)
}

fn fixed_cli_command(command: &str) -> &'static str {
    match command {
        "list_tools" => "list_tools",
        "describe" => "describe",
        "mcp_config" => "mcp_config",
        "manifest" => "manifest",
        "call" => "call",
        "stop" => "stop",
        "status" => "status",
        "recording" => "recording",
        "dump_docs" => "dump_docs",
        "update" => "update",
        "check_update" => "check_update",
        "doctor" => "doctor",
        "diagnose" => "diagnose",
        "permissions" => "permissions",
        "autostart" => "autostart",
        "kwin_capture" => "kwin_capture",
        "skills" => "skills",
        "extension" => "extension",
        "config" => "config",
        _ => "other",
    }
}

pub(crate) fn fixed_tool_name(tool_name: &str) -> String {
    if cua_driver_core::tool::default_capabilities_for(tool_name).is_empty() {
        "other".into()
    } else {
        // Every canonical tool is asserted by cua-driver-core tests to have a
        // capability entry. Returning the original value is therefore safe:
        // arbitrary argv can reach this branch only when it matches that
        // compile-time registry vocabulary exactly.
        tool_name.to_owned()
    }
}

pub(crate) fn fixed_cli_operation(command: &str, operation: &str) -> &'static str {
    match command {
        "recording" => match operation {
            "start" => "start",
            "stop" => "stop",
            "status" => "status",
            "render" => "render",
            _ => "other",
        },
        "permissions" => match operation {
            "status" => "status",
            "grant" => "grant",
            "vnc" => "vnc",
            _ => "other",
        },
        "config" => match operation {
            "show" => "show",
            "get" => "get",
            "set" => "set",
            "reset" => "reset",
            _ => "other",
        },
        "autostart" => match operation {
            "enable" => "enable",
            "disable" => "disable",
            "status" => "status",
            "kick" => "kick",
            _ => "other",
        },
        "kwin_capture" => match operation {
            "status" => "status",
            "on" => "on",
            "off" => "off",
            _ => "other",
        },
        "skills" => match operation {
            "install" => "install",
            "update" => "update",
            "uninstall" => "uninstall",
            "status" => "status",
            "path" => "path",
            _ => "other",
        },
        "extension" => match operation {
            "list" => "list",
            "info" => "info",
            "status" => "status",
            "install" => "install",
            "update" => "update",
            "uninstall" => "uninstall",
            "path" => "path",
            _ => "other",
        },
        "update" => match operation {
            "apply" => "apply",
            "check_only" => "check_only",
            _ => "other",
        },
        _ => "not_applicable",
    }
}

#[cfg(test)]
fn fixed_cli_client_kind(command: &str, client_kind: &str) -> &'static str {
    if command != "mcp_config" {
        return "not_applicable";
    }
    match client_kind {
        "generic" => "generic",
        "claude_code" => "claude_code",
        "codex" => "codex",
        "cursor" => "cursor",
        "openclaw" => "openclaw",
        "opencode" => "opencode",
        "hermes" => "hermes",
        "pi" => "pi",
        "antigravity" => "antigravity",
        "qwen_code" => "qwen_code",
        "factory_droid" => "factory_droid",
        "zcode" => "zcode",
        "deepseek_harness" => "deepseek_harness",
        _ => "other",
    }
}

pub(crate) fn bounded_properties(entries: &[(&str, Value)]) -> Map<String, Value> {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

fn lifecycle_properties(channel: &'static str) -> Map<String, Value> {
    bounded_properties(&[
        ("install_channel", Value::String(channel.to_owned())),
        ("product_version", Value::String(release_version())),
    ])
}

fn build_payload(
    event_name: &str,
    properties: &Map<String, Value>,
    identity: &InstallationIdentity,
    transport: Transport,
) -> Value {
    let mut event_properties = properties.clone();
    event_properties.insert("telemetry_schema_version".into(), Value::from(3));
    event_properties
        .entry("product_version")
        .or_insert_with(|| Value::String(current_product_version().into()));
    event_properties.insert("os_family".into(), Value::String(os_family().into()));
    event_properties.insert("os_major".into(), Value::String(os_major()));
    event_properties.insert("arch".into(), Value::String(arch().into()));
    event_properties.insert("is_ci".into(), Value::Bool(is_ci()));
    event_properties.insert(
        "is_synthetic".into(),
        Value::Bool(parse_env_bool(ENV_TELEMETRY_SYNTHETIC).unwrap_or(false)),
    );
    event_properties.insert("transport".into(), Value::String(transport.as_str().into()));
    event_properties.insert(
        "process_session_id".into(),
        Value::String(process_session_id()),
    );
    event_properties.insert("id_persisted".into(), Value::Bool(identity.persisted));
    event_properties.insert("$process_person_profile".into(), Value::Bool(false));
    // No location lookup from the request IP (same as Lume and the cua SDK).
    event_properties.insert("$geoip_disable".into(), Value::Bool(true));
    event_properties.insert("$lib".into(), Value::String("cua-driver-rs".into()));
    event_properties.insert(
        "$lib_version".into(),
        Value::String(current_product_version().into()),
    );

    serde_json::json!({
        "api_key": POSTHOG_API_KEY,
        "event": event_name,
        "distinct_id": identity.id,
        "properties": event_properties,
    })
}

fn dispatch_background_task(task: impl FnOnce() + Send + 'static) {
    // Unit tests run in one process, so a capture from any test (e.g. an MCP
    // session started by an HTTP transport test) would hold PENDING_SENDS
    // above zero while the flush test asserts it starts at zero. Payload shape
    // and rollup flush semantics are covered by deterministic helpers.
    if cfg!(test) {
        return;
    }
    PENDING_SENDS.fetch_add(1, Ordering::SeqCst);
    let wrapped = move || {
        let _pending = PendingSendGuard;
        task();
    };
    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::task::spawn_blocking(wrapped);
    } else if std::thread::Builder::new()
        .name("cua-telemetry".into())
        .spawn(wrapped)
        .is_err()
    {
        finish_pending_send();
    }
}

fn spawn_payload(event_name: &'static str, payload: Value) {
    dispatch_background_task(move || {
        if let Err(error) = post_to_posthog(&payload) {
            debug_log(format_args!("{event_name} failed: {error}"));
        }
    });
}

fn spawn_rollup_payload(home: PathBuf, pending: PendingRollupFlush, now: u64, payload: Value) {
    dispatch_background_task(move || {
        let mut poster = post_to_posthog;
        if post_success(&mut poster, &payload, event::DAILY_SUMMARY) {
            commit_rollup_flush(&home, &pending, now);
        }
    });
}

static PENDING_SENDS: AtomicUsize = AtomicUsize::new(0);
static PENDING_WAIT: OnceLock<(Mutex<()>, Condvar)> = OnceLock::new();

struct PendingSendGuard;

impl Drop for PendingSendGuard {
    fn drop(&mut self) {
        finish_pending_send();
    }
}

fn finish_pending_send() {
    if let Some((lock, ready)) = PENDING_WAIT.get() {
        let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        PENDING_SENDS.fetch_sub(1, Ordering::SeqCst);
        ready.notify_all();
    } else {
        PENDING_SENDS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Give already-enqueued telemetry a bounded chance to finish when a
/// long-running MCP process is about to force-exit.
pub(crate) fn flush_pending(timeout: Duration) {
    if PENDING_SENDS.load(Ordering::SeqCst) == 0 {
        return;
    }
    let wait = PENDING_WAIT.get_or_init(|| (Mutex::new(()), Condvar::new()));
    let deadline = std::time::Instant::now() + timeout;
    let mut guard = wait
        .0
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    while PENDING_SENDS.load(Ordering::SeqCst) > 0 {
        let now = std::time::Instant::now();
        if now >= deadline {
            break;
        }
        let (next, result) = wait
            .1
            .wait_timeout(guard, deadline - now)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard = next;
        if result.timed_out() {
            break;
        }
    }
}

fn post_to_posthog(payload: &Value) -> Result<u16, String> {
    post_to_posthog_with_timeout(payload, Duration::from_secs(POSTHOG_TIMEOUT_SECS))
}

fn post_to_posthog_with_timeout(payload: &Value, timeout: Duration) -> Result<u16, String> {
    // Unit tests drive the real capture paths; none of them may reach the
    // network, whatever the developer's or runner's opt-out variables say.
    if cfg!(test) {
        return Err("telemetry delivery is disabled in unit tests".to_owned());
    }
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .build()
        .new_agent();
    match agent
        .post(POSTHOG_CAPTURE_URL)
        .header("Content-Type", "application/json")
        .send_json(payload)
    {
        Ok(response) => Ok(response.status().as_u16()),
        Err(error) => Err(error.to_string()),
    }
}

fn telemetry_home_dir() -> Option<PathBuf> {
    crate::bundle::app_paths().telemetry_dir
}

fn home_root() -> Option<PathBuf> {
    crate::bundle::app_paths().user_home
}

fn config_path() -> Option<PathBuf> {
    telemetry_home_dir().map(|home| home.join(CONFIG_FILE_NAME))
}

fn marker_path(name: &str) -> Option<PathBuf> {
    telemetry_home_dir().map(|home| home.join(name))
}

fn release_marker_path_in(home: &Path, version: &str) -> PathBuf {
    let safe: String = version
        .chars()
        .filter(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_')
        })
        .take(80)
        .collect();
    home.join(RELEASE_RECORDED_DIRECTORY).join(safe)
}

fn release_marker_path(version: &str) -> Option<PathBuf> {
    telemetry_home_dir().map(|home| release_marker_path_in(&home, version))
}

fn read_config() -> Value {
    config_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|json| serde_json::from_str(&json).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(Map::new()))
}

fn persisted_enabled() -> Option<bool> {
    read_config()
        .get(CONFIG_ENABLED_KEY)
        .and_then(Value::as_bool)
}

fn is_symlink_or_reparse(metadata: &std::fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if (metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

fn reject_symlink_or_non_regular_dest(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if is_symlink_or_reparse(&metadata) || !metadata.file_type().is_file() {
                return Err(format!(
                    "refusing to write telemetry file at non-regular path {}",
                    path.display()
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("failed to inspect {}: {error}", path.display())),
    }
}

fn write_json_atomic<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "invalid config path".to_owned())?;
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
    reject_symlink_or_non_regular_dest(path)?;
    let temporary = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    let json = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
    let mut created_temporary = false;
    let result = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let mut file = options
            .open(&temporary)
            .map_err(|error| format!("failed to create {}: {error}", temporary.display()))?;
        created_temporary = true;
        file.write_all(&json)
            .map_err(|error| format!("failed to write {}: {error}", temporary.display()))?;
        file.flush()
            .map_err(|error| format!("failed to write {}: {error}", temporary.display()))?;
        drop(file);
        #[cfg(windows)]
        match std::fs::symlink_metadata(path) {
            Ok(metadata) => {
                if is_symlink_or_reparse(&metadata) || !metadata.file_type().is_file() {
                    return Err(format!(
                        "refusing to write telemetry file at non-regular path {}",
                        path.display()
                    ));
                }
                std::fs::remove_file(path)
                    .map_err(|error| format!("failed to replace {}: {error}", path.display()))?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!("failed to replace {}: {error}", path.display()));
            }
        }
        #[cfg(not(windows))]
        reject_symlink_or_non_regular_dest(path)?;
        std::fs::rename(&temporary, path)
            .map_err(|error| format!("failed to replace {}: {error}", path.display()))
    })();
    if result.is_err() && created_temporary {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

fn remove_file_if_exists(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("failed to remove {}: {error}", path.display())),
    }
}

fn write_marker(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
    }
    std::fs::write(path, "1")
        .map_err(|error| format!("failed to write {}: {error}", path.display()))
}

fn open_lock_file(home: &Path, name: &str) -> Result<File, String> {
    std::fs::create_dir_all(home)
        .map_err(|error| format!("failed to create {}: {error}", home.display()))?;
    let path = home.join(name);
    #[cfg(windows)]
    reject_symlink_or_non_regular_dest(&path)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options
        .open(&path)
        .map_err(|error| format!("failed to open telemetry state lock: {error}"))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("failed to inspect telemetry state lock: {error}"))?;
    if is_symlink_or_reparse(&metadata) || !metadata.file_type().is_file() {
        return Err(format!(
            "refusing to use non-regular telemetry state lock {}",
            path.display()
        ));
    }
    Ok(file)
}

fn try_lifecycle_lock(home: &Path) -> Option<File> {
    let file = match open_lock_file(home, TELEMETRY_LIFECYCLE_LOCK_FILE_NAME) {
        Ok(file) => file,
        Err(error) => {
            debug_log(format_args!("lifecycle lock unavailable: {error}"));
            return None;
        }
    };
    match file.try_lock() {
        Ok(()) => Some(file),
        Err(TryLockError::WouldBlock) => {
            debug_log(format_args!("lifecycle registration already in progress"));
            None
        }
        Err(TryLockError::Error(error)) => {
            debug_log(format_args!("failed to lock telemetry lifecycle: {error}"));
            None
        }
    }
}

fn migrate_legacy_telemetry_home() {
    if crate::env_vars::var_os(ENV_TELEMETRY_HOME).is_some()
        || crate::bundle::is_local_installation()
    {
        return;
    }
    let Some(root) = home_root() else {
        return;
    };
    let legacy = root.join(LEGACY_HOME_SUBDIRECTORY);
    let current = root.join(HOME_SUBDIRECTORY);
    if !legacy.is_dir() {
        return;
    }
    let _ = std::fs::create_dir_all(&current);
    let Ok(identity_lock) = open_lock_file(&current, TELEMETRY_IDENTITY_LOCK_FILE_NAME) else {
        return;
    };
    if identity_lock.lock().is_err() {
        return;
    }
    for name in [TELEMETRY_ID_FILE_NAME, INSTALLATION_RECORDED_FILE_NAME] {
        let source = legacy.join(name);
        let destination = current.join(name);
        if source.exists() && !destination.exists() {
            let _ = std::fs::rename(&source, &destination);
        }
    }
    let _ = std::fs::remove_dir(&legacy);
}

fn read_install_id() -> Option<String> {
    migrate_legacy_telemetry_home();
    let path = marker_path(TELEMETRY_ID_FILE_NAME)?;
    read_install_id_path(&path)
}

fn read_install_id_path(path: &Path) -> Option<String> {
    let value = std::fs::read_to_string(path).ok()?;
    let trimmed = value.trim();
    if uuid::Uuid::parse_str(trimmed).is_ok() {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

fn get_or_create_install_id() -> Option<InstallationIdentity> {
    load_or_create_install_id_uncached()
}

fn load_or_create_install_id_uncached() -> Option<InstallationIdentity> {
    if let Some(id) = read_install_id() {
        return Some(InstallationIdentity {
            id,
            persisted: true,
        });
    }
    let Some(path) = marker_path(TELEMETRY_ID_FILE_NAME) else {
        static EPHEMERAL_ID: OnceLock<String> = OnceLock::new();
        return Some(InstallationIdentity {
            id: EPHEMERAL_ID
                .get_or_init(|| uuid::Uuid::new_v4().to_string())
                .clone(),
            persisted: false,
        });
    };
    let candidate = uuid::Uuid::new_v4().to_string();
    match persist_install_id_if_absent(&path, &candidate) {
        Ok(id) => Some(InstallationIdentity {
            id,
            persisted: true,
        }),
        Err(error) => {
            debug_log(format_args!("installation identity unavailable: {error}"));
            None
        }
    }
}

fn persist_install_id_if_absent(path: &Path, candidate: &str) -> Result<String, String> {
    let home = path
        .parent()
        .ok_or_else(|| "invalid telemetry identity path".to_owned())?;
    let identity_lock = open_lock_file(home, TELEMETRY_IDENTITY_LOCK_FILE_NAME)?;
    identity_lock
        .lock()
        .map_err(|error| format!("failed to lock telemetry identity: {error}"))?;

    if let Some(id) = read_install_id_path(path) {
        return Ok(id);
    }

    let temporary = home.join(format!(".telemetry-id-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = File::create(&temporary)
            .map_err(|error| format!("failed to write telemetry identity: {error}"))?;
        file.write_all(candidate.as_bytes())
            .map_err(|error| format!("failed to write telemetry identity: {error}"))?;
        file.sync_data()
            .map_err(|error| format!("failed to sync telemetry identity: {error}"))?;

        #[cfg(windows)]
        if path.exists() {
            std::fs::remove_file(path)
                .map_err(|error| format!("failed to replace telemetry identity: {error}"))?;
        }
        std::fs::rename(&temporary, path)
            .map_err(|error| format!("failed to persist telemetry identity: {error}"))?;
        Ok(candidate.to_owned())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

fn redact_id(id: &str) -> String {
    format!("{}…", id.chars().take(8).collect::<String>())
}

fn current_product_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

fn release_version() -> String {
    crate::env_vars::var(ENV_RELEASE_VERSION)
        .and_then(|value| strict_release_version(&value))
        .unwrap_or_else(|| current_product_version().to_owned())
}

fn strict_release_version(raw: &str) -> Option<String> {
    let value = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    if value.is_empty() || value.len() > 64 || value.contains('+') {
        return None;
    }
    let (core, prerelease) = value
        .split_once('-')
        .map_or((value, None), |(core, suffix)| (core, Some(suffix)));
    let components: Vec<&str> = core.split('.').collect();
    if components.len() != 3
        || components.iter().any(|part| {
            part.is_empty() || part.len() > 6 || !part.chars().all(|c| c.is_ascii_digit())
        })
    {
        return None;
    }
    if prerelease.is_some_and(|suffix| {
        suffix.is_empty()
            || suffix.len() > 32
            || suffix.split('.').any(|part| part.is_empty())
            || !suffix
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
    }) {
        return None;
    }
    Some(value.to_owned())
}

fn duration_bucket(elapsed: Duration) -> &'static str {
    match elapsed.as_millis() {
        0..=99 => "lt_100ms",
        100..=499 => "100_499ms",
        500..=1_999 => "500ms_1_999ms",
        2_000..=9_999 => "2s_9_999ms",
        _ => "gte_10s",
    }
}

fn install_channel() -> &'static str {
    crate::env_vars::var(ENV_INSTALL_CHANNEL)
        .and_then(|value| normalize_install_channel(&value))
        .or_else(|| {
            marker_path(TELEMETRY_INSTALL_CHANNEL_FILE_NAME)
                .and_then(|path| std::fs::read_to_string(path).ok())
                .and_then(|value| normalize_install_channel(&value))
        })
        .unwrap_or("first_run")
}

fn normalize_install_channel(value: &str) -> Option<&'static str> {
    match value.trim() {
        "install_script" => Some("install_script"),
        "update_apply" => Some("update_apply"),
        "python_package" => Some("python_package"),
        "manual_binary" => Some("manual_binary"),
        "first_run" => Some("first_run"),
        _ => None,
    }
}

fn process_session_id() -> String {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| uuid::Uuid::new_v4().to_string()).clone()
}

fn parse_env_bool(name: &str) -> Option<bool> {
    let value = crate::env_vars::var(name)?;
    match value.trim().to_ascii_lowercase().as_str() {
        "0" | "false" | "no" | "off" => Some(false),
        "1" | "true" | "yes" | "on" => Some(true),
        _ => None,
    }
}

fn debug_enabled() -> bool {
    parse_env_bool(ENV_TELEMETRY_DEBUG).unwrap_or(false)
}

fn debug_log(args: std::fmt::Arguments<'_>) {
    if debug_enabled() {
        eprintln!("[telemetry] {args}");
    } else {
        tracing::debug!(target: "cua_driver::telemetry", "{args}");
    }
}

fn os_family() -> &'static str {
    match std::env::consts::OS {
        "macos" => "macos",
        "windows" => "windows",
        "linux" => "linux",
        _ => "other",
    }
}

fn os_major() -> String {
    static OS_MAJOR: OnceLock<String> = OnceLock::new();
    OS_MAJOR
        .get_or_init(|| {
            let raw = os_version();
            let start = raw.find(|character: char| character.is_ascii_digit());
            let Some(start) = start else {
                return "unknown".into();
            };
            raw[start..]
                .split(|character: char| !character.is_ascii_digit())
                .next()
                .filter(|value| !value.is_empty())
                .unwrap_or("unknown")
                .to_owned()
        })
        .clone()
}

fn os_version() -> String {
    #[cfg(target_os = "macos")]
    let command = std::process::Command::new("sw_vers")
        .arg("-productVersion")
        .output();
    #[cfg(target_os = "windows")]
    let command = {
        let mut command = std::process::Command::new("cmd");
        command.args(["/c", "ver"]);
        // Detached telemetry workers run under DETACHED_PROCESS with no console;
        // without CREATE_NO_WINDOW, `cmd /c ver` allocates and flashes a window.
        cua_driver_core::process::ManagedChild::builder()
            .no_window()
            .configure(&mut command);
        command.output()
    };
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/etc/os-release")
            .ok()
            .and_then(|contents| {
                contents
                    .lines()
                    .find_map(|line| line.strip_prefix("VERSION_ID=").map(str::to_owned))
            })
            .map(|value| value.trim_matches('"').to_owned())
            .unwrap_or_else(|| "unknown".into())
    }
    #[cfg(not(target_os = "linux"))]
    command
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .unwrap_or_else(|| "unknown".into())
}

fn arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x86_64",
        "x86" => "x86",
        _ => "other",
    }
}

const CI_VARIABLES: &[&str] = &[
    "CI",
    "CONTINUOUS_INTEGRATION",
    "GITHUB_ACTIONS",
    "GITLAB_CI",
    "JENKINS_URL",
    "CIRCLECI",
    "BUILDKITE",
    "TF_BUILD",
    "TEAMCITY_VERSION",
    "TRAVIS",
    "APPVEYOR",
    "BITBUCKET_BUILD_NUMBER",
    "CODEBUILD_BUILD_ID",
    "DRONE",
    "HUDSON_URL",
    "CI_NAME",
];

fn is_ci() -> bool {
    CI_VARIABLES.iter().any(|name| {
        crate::env_vars::var_os(name).is_some_and(|value| {
            let value = value.to_string_lossy();
            let trimmed = value.trim();
            !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false")
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command};
    use std::sync::Mutex;
    use std::time::Instant;

    use crate::env_vars::Overrides;

    // Telemetry tests share process-wide statics (pending sends, session
    // aggregates), so they still run one at a time. Environment changes are
    // thread-local `Overrides`, never `std::env::set_var`.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
    const TEST_CHILD_KIND: &str = "CUA_DRIVER_TELEMETRY_TEST_CHILD_KIND";
    const TEST_CHILD_ROOT: &str = "CUA_DRIVER_TELEMETRY_TEST_CHILD_ROOT";
    const TEST_CHILD_INDEX: &str = "CUA_DRIVER_TELEMETRY_TEST_CHILD_INDEX";
    const TEST_CHILD_CANDIDATE: &str = "CUA_DRIVER_TELEMETRY_TEST_CHILD_CANDIDATE";

    fn with_isolated_home<R>(test: impl FnOnce(&Path) -> R) -> R {
        let root = std::env::temp_dir().join(format!("cua-telemetry-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut env = Overrides::new();
        env.set(ENV_TELEMETRY_HOME, root.join(HOME_SUBDIRECTORY))
            .unset(ENV_TELEMETRY_ENABLED)
            .unset(ENV_TELEMETRY_ENABLED_COMPAT)
            .unset("DO_NOT_TRACK")
            .unset("CUA_TELEMETRY")
            .unset("CUA_HOME");
        for name in CI_VARIABLES {
            env.unset(name);
        }
        let result = test(&root);
        drop(env);
        let _ = std::fs::remove_dir_all(&root);
        result
    }

    fn wait_for_path(path: &Path, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if path.exists() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        path.exists()
    }

    fn wait_for_children_ready(directory: &Path, count: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let ready = std::fs::read_dir(directory)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().starts_with("ready-"))
                .count();
            if ready == count {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    fn wait_for_child(child: &mut Child, timeout: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait().expect("poll test child") {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        child.try_wait().expect("poll test child")
    }

    fn spawn_test_child(kind: &str, root: &Path, index: usize) -> Child {
        let mut command = Command::new(std::env::current_exe().expect("current test executable"));
        Overrides::apply(&mut command);
        command
            .arg(match kind {
                "identity" => "telemetry::tests::identity_process_child",
                "lifecycle-winner" | "lifecycle-contender" => {
                    "telemetry::tests::lifecycle_process_child"
                }
                _ => panic!("unknown test child kind"),
            })
            .arg("--exact")
            .arg("--nocapture")
            .env(TEST_CHILD_KIND, kind)
            .env(TEST_CHILD_ROOT, root)
            .env(TEST_CHILD_INDEX, index.to_string())
            .env(TEST_CHILD_CANDIDATE, uuid::Uuid::new_v4().to_string())
            .spawn()
            .expect("spawn telemetry test child")
    }

    #[test]
    fn identity_process_child() {
        if std::env::var(TEST_CHILD_KIND).ok().as_deref() != Some("identity") {
            return;
        }
        let root = PathBuf::from(std::env::var_os(TEST_CHILD_ROOT).expect("test child root"));
        let index = std::env::var(TEST_CHILD_INDEX).expect("test child index");
        let candidate = std::env::var(TEST_CHILD_CANDIDATE).expect("test child candidate");
        std::fs::write(root.join(format!("ready-{index}")), "1").expect("signal ready");
        assert!(wait_for_path(&root.join("go"), Duration::from_secs(15)));
        let path = marker_path(TELEMETRY_ID_FILE_NAME).expect("identity path");
        let id = persist_install_id_if_absent(&path, &candidate).expect("persist identity");
        std::fs::write(root.join(format!("result-{index}")), id).expect("write result");
    }

    #[test]
    fn lifecycle_process_child() {
        let Ok(kind) = std::env::var(TEST_CHILD_KIND) else {
            return;
        };
        if !matches!(kind.as_str(), "lifecycle-winner" | "lifecycle-contender") {
            return;
        }
        let root = PathBuf::from(std::env::var_os(TEST_CHILD_ROOT).expect("test child root"));
        let index = std::env::var(TEST_CHILD_INDEX).expect("test child index");
        let mut call = 0usize;
        capture_install_with_poster(|payload| {
            call += 1;
            std::fs::write(
                root.join(format!("event-{index}-{call}.json")),
                serde_json::to_vec(payload).expect("serialize captured event"),
            )
            .expect("write captured event");
            if kind == "lifecycle-winner" && call == 1 {
                std::fs::write(root.join("winner-ready"), "1").expect("signal winner ready");
                if !wait_for_path(&root.join("release-winner"), Duration::from_secs(15)) {
                    return Err("parent did not release lifecycle winner".to_owned());
                }
            }
            Ok(200)
        });
        std::fs::write(
            root.join(format!("observed-id-{index}")),
            read_install_id().unwrap_or_default(),
        )
        .expect("write observed identity");
    }

    #[test]
    fn installation_identity_creation_is_atomic_across_processes() {
        let _guard = env_lock();
        with_isolated_home(|root| {
            const CHILDREN: usize = 8;
            let mut children: Vec<_> = (0..CHILDREN)
                .map(|index| spawn_test_child("identity", root, index))
                .collect();
            assert!(wait_for_children_ready(
                root,
                CHILDREN,
                Duration::from_secs(15)
            ));
            std::fs::write(root.join("go"), "1").unwrap();
            for child in &mut children {
                let status = wait_for_child(child, Duration::from_secs(15));
                if status.is_none() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                assert!(
                    status.is_some_and(|status| status.success()),
                    "identity child must finish successfully"
                );
            }

            let persisted = read_install_id().expect("persisted identity");
            assert!(uuid::Uuid::parse_str(&persisted).is_ok());
            for index in 0..CHILDREN {
                let observed = std::fs::read_to_string(root.join(format!("result-{index}")))
                    .expect("child result");
                assert_eq!(observed, persisted);
            }
        });
    }

    #[test]
    fn lifecycle_registration_is_single_writer_and_non_blocking_across_processes() {
        let _guard = env_lock();
        with_isolated_home(|root| {
            let mut winner = spawn_test_child("lifecycle-winner", root, 0);
            assert!(wait_for_path(
                &root.join("winner-ready"),
                Duration::from_secs(15)
            ));

            let mut contender = spawn_test_child("lifecycle-contender", root, 1);
            let contender_status = wait_for_child(&mut contender, Duration::from_secs(5));
            if contender_status.is_none() {
                let _ = std::fs::write(root.join("release-winner"), "1");
                let _ = contender.kill();
                let _ = winner.kill();
            }
            assert!(
                contender_status.is_some_and(|status| status.success()),
                "contender must skip a busy lifecycle lock without waiting for network delivery"
            );

            std::fs::write(root.join("release-winner"), "1").unwrap();
            let winner_status = wait_for_child(&mut winner, Duration::from_secs(15));
            if winner_status.is_none() {
                let _ = winner.kill();
                let _ = winner.wait();
            }
            assert!(
                winner_status.is_some_and(|status| status.success()),
                "lifecycle winner must finish successfully"
            );

            let mut events = std::fs::read_dir(root)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().starts_with("event-"))
                .map(|entry| {
                    serde_json::from_slice::<Value>(&std::fs::read(entry.path()).unwrap()).unwrap()
                })
                .collect::<Vec<_>>();
            events.sort_by_key(|event| event["event"].as_str().unwrap_or_default().to_owned());
            assert_eq!(events.len(), 2);
            assert_eq!(
                events
                    .iter()
                    .filter(|item| item["event"] == event::INSTALLATION_REGISTERED)
                    .count(),
                1
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|item| item["event"] == event::RELEASE_INSTALLED)
                    .count(),
                1
            );
            let persisted = read_install_id().expect("persisted identity");
            assert!(events.iter().all(|item| item["distinct_id"] == persisted));
            for index in 0..=1 {
                assert_eq!(
                    std::fs::read_to_string(root.join(format!("observed-id-{index}"))).unwrap(),
                    persisted
                );
            }
            assert!(root
                .join(HOME_SUBDIRECTORY)
                .join(INSTALLATION_RECORDED_FILE_NAME)
                .exists());
            assert!(release_marker_path(current_product_version())
                .unwrap()
                .exists());
        });
    }

    #[test]
    fn precedence_is_environment_then_persisted_then_default() {
        let _guard = env_lock();
        with_isolated_home(|_| {
            assert_eq!(effective_enabled(), (true, "default"));
            set_enabled(false).unwrap();
            assert_eq!(effective_enabled(), (false, "persisted"));
            let mut env = Overrides::new();
            env.set(ENV_TELEMETRY_ENABLED, "true");
            assert_eq!(effective_enabled(), (true, "environment"));
        });
    }

    #[test]
    fn shared_cua_switches_turn_the_driver_off() {
        let _guard = env_lock();
        with_isolated_home(|home| {
            assert_eq!(effective_enabled(), (true, "default"));
            let mut env = Overrides::new();
            env.set("DO_NOT_TRACK", "1")
                .set(ENV_TELEMETRY_ENABLED, "true");
            assert_eq!(effective_enabled(), (false, "do_not_track"));
            env.unset("DO_NOT_TRACK")
                .unset(ENV_TELEMETRY_ENABLED)
                .set("CUA_TELEMETRY", "0");
            assert_eq!(effective_enabled(), (false, "environment_shared"));
            env.unset("CUA_TELEMETRY");
            let cua_home = home.join("cua-home");
            std::fs::create_dir_all(&cua_home).unwrap();
            std::fs::write(
                cua_home.join("config.toml"),
                "[telemetry]\nenabled = \"off\"\n",
            )
            .unwrap();
            env.set("CUA_HOME", &cua_home);
            assert_eq!(effective_enabled(), (false, "shared_config"));
            // The driver's own switch still wins over the shared file.
            env.set(ENV_TELEMETRY_ENABLED, "true");
            assert_eq!(effective_enabled(), (true, "environment"));
        });
    }

    #[test]
    fn persisted_install_channel_prevents_first_run_attribution_race() {
        let _guard = env_lock();
        with_isolated_home(|root| {
            let home = root.join(HOME_SUBDIRECTORY);
            std::fs::create_dir_all(&home).unwrap();
            std::fs::write(
                home.join(TELEMETRY_INSTALL_CHANNEL_FILE_NAME),
                "install_script",
            )
            .unwrap();
            assert_eq!(install_channel(), "install_script");

            let mut env = Overrides::new();
            env.set(ENV_INSTALL_CHANNEL, "update_apply");
            assert_eq!(install_channel(), "update_apply");
            env.unset(ENV_INSTALL_CHANNEL);

            std::fs::write(home.join(TELEMETRY_INSTALL_CHANNEL_FILE_NAME), "invalid").unwrap();
            assert_eq!(install_channel(), "first_run");
        });
    }

    #[test]
    fn disabled_install_makes_no_request_or_marker_and_keeps_existing_id() {
        let _guard = env_lock();
        with_isolated_home(|root| {
            let home = root.join(HOME_SUBDIRECTORY);
            std::fs::create_dir_all(&home).unwrap();
            let id = uuid::Uuid::new_v4().to_string();
            std::fs::write(home.join(TELEMETRY_ID_FILE_NAME), &id).unwrap();
            set_enabled(false).unwrap();
            let mut env = Overrides::new();
            env.set(ENV_TELEMETRY_ENABLED, "false");
            let mut calls = 0;
            capture_install_with_poster(|_| {
                calls += 1;
                Ok(200)
            });
            assert_eq!(calls, 0);
            assert_eq!(read_install_id().as_deref(), Some(id.as_str()));
            assert!(!home.join(INSTALLATION_RECORDED_FILE_NAME).exists());
            assert!(!home.join(TELEMETRY_RETRY_AFTER_FILE_NAME).exists());
        });
    }

    #[test]
    fn disabled_permissions_events_do_not_create_an_installation_id() {
        let _guard = env_lock();
        with_isolated_home(|_| {
            set_enabled(false).unwrap();
            capture_permissions_gate_started(true, false);
            capture_permissions_gate_dismissed(true, false, Duration::from_secs(3));
            capture_permissions_gate_completed(
                true,
                false,
                true,
                true,
                "dismissed_then_granted",
                Duration::from_secs(3),
            );
            assert!(read_install_id().is_none());
        });
    }

    #[test]
    fn permissions_resolution_covers_grant_dismissal_recovery_and_timeout() {
        assert_eq!(permissions_gate_resolution(false, false), "granted");
        assert_eq!(
            permissions_gate_resolution(false, true),
            "dismissed_then_granted"
        );
        assert_eq!(permissions_gate_resolution(true, false), "timeout");
        assert_eq!(permissions_gate_resolution(true, true), "timeout");
    }

    /// A process forked by a parallel test holds a copy of the lifecycle lock
    /// descriptor until it execs, which makes the non-blocking lock report
    /// busy. Retry until the poster runs so that window cannot fail the test.
    fn capture_install_until_posted(mut post: impl FnMut(&Value) -> Result<u16, String>) {
        for _ in 0..200 {
            let mut posted = false;
            capture_install_with_poster(|payload| {
                posted = true;
                post(payload)
            });
            if posted {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("lifecycle lock stayed busy");
    }

    #[test]
    fn lifecycle_markers_are_written_only_after_each_2xx() {
        let _guard = env_lock();
        with_isolated_home(|root| {
            let home = root.join(HOME_SUBDIRECTORY);
            let mut calls = 0;
            capture_install_until_posted(|_| {
                calls += 1;
                if calls == 1 {
                    Ok(200)
                } else {
                    Ok(500)
                }
            });
            assert!(home.join(INSTALLATION_RECORDED_FILE_NAME).exists());
            assert!(!release_marker_path(current_product_version())
                .unwrap()
                .exists());

            remove_file_if_exists(&home.join(TELEMETRY_RETRY_AFTER_FILE_NAME)).unwrap();
            capture_install_until_posted(|_| Ok(200));
            assert!(release_marker_path(current_product_version())
                .unwrap()
                .exists());
        });
    }

    #[test]
    fn failed_lifecycle_delivery_defers_retries_without_marking_success() {
        let _guard = env_lock();
        with_isolated_home(|root| {
            let home = root.join(HOME_SUBDIRECTORY);
            let mut calls = 0;
            capture_install_until_posted(|_| {
                calls += 1;
                Ok(503)
            });
            assert_eq!(calls, 1);
            assert!(lifecycle_retry_deferred());
            assert!(!home.join(INSTALLATION_RECORDED_FILE_NAME).exists());

            capture_install_with_poster(|_| {
                calls += 1;
                Ok(200)
            });
            assert_eq!(
                calls, 1,
                "retry backoff must prevent per-command network stalls"
            );
        });
    }

    #[test]
    fn reset_erases_identity_and_markers_but_preserves_preference() {
        let _guard = env_lock();
        with_isolated_home(|root| {
            set_enabled(false).unwrap();
            let home = root.join(HOME_SUBDIRECTORY);
            std::fs::write(
                home.join(TELEMETRY_ID_FILE_NAME),
                uuid::Uuid::new_v4().to_string(),
            )
            .unwrap();
            write_marker(&home.join(INSTALLATION_RECORDED_FILE_NAME)).unwrap();
            write_marker(&release_marker_path("1.2.3").unwrap()).unwrap();
            write_rollup_state(&home, &DailyRollupState::default()).unwrap();
            reset_id().unwrap();
            assert_eq!(persisted_enabled(), Some(false));
            assert!(read_install_id().is_none());
            assert!(!home.join(INSTALLATION_RECORDED_FILE_NAME).exists());
            assert!(!home.join(ROLLUP_FILE_NAME).exists());
            assert!(home.join(TELEMETRY_IDENTITY_LOCK_FILE_NAME).exists());
            assert!(home.join(ROLLUP_LOCK_FILE_NAME).exists());
        });
    }

    #[test]
    fn reset_erases_legacy_identity_before_migration_can_restore_it() {
        let _guard = env_lock();
        let root =
            std::env::temp_dir().join(format!("cua-telemetry-reset-{}", uuid::Uuid::new_v4()));
        let current = root.join(HOME_SUBDIRECTORY);
        let legacy = root.join(LEGACY_HOME_SUBDIRECTORY);
        std::fs::create_dir_all(&legacy).unwrap();
        let legacy_id = uuid::Uuid::new_v4().to_string();
        std::fs::write(legacy.join(TELEMETRY_ID_FILE_NAME), &legacy_id).unwrap();
        std::fs::write(legacy.join(INSTALLATION_RECORDED_FILE_NAME), "1").unwrap();

        reset_id_in_homes(&current, Some(&legacy)).unwrap();
        assert!(!current.join(TELEMETRY_ID_FILE_NAME).exists());
        assert!(!legacy.join(TELEMETRY_ID_FILE_NAME).exists());
        assert!(!legacy.join(INSTALLATION_RECORDED_FILE_NAME).exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn v3_payload_disables_geoip_and_sends_no_ip_or_client_timestamp() {
        let _guard = env_lock();
        let identity = InstallationIdentity {
            id: "test-id".into(),
            persisted: true,
        };
        let payload = build_payload(
            event::MCP_TOOL_COMPLETED,
            &bounded_properties(&[
                ("tool_name", Value::String("click".into())),
                ("success", Value::Bool(true)),
            ]),
            &identity,
            Transport::McpStdio,
        );
        assert!(payload.get("timestamp").is_none());
        let properties = payload["properties"].as_object().unwrap();
        for required in [
            "telemetry_schema_version",
            "product_version",
            "os_family",
            "os_major",
            "arch",
            "is_ci",
            "is_synthetic",
            "transport",
            "process_session_id",
            "id_persisted",
            "$process_person_profile",
            "$lib",
            "$lib_version",
            "tool_name",
            "success",
        ] {
            assert!(properties.contains_key(required), "missing {required}");
        }
        assert_eq!(properties["telemetry_schema_version"], 3);
        assert_eq!(properties["is_synthetic"], false);
        assert_eq!(properties["$geoip_disable"], true);
        assert!(!properties.contains_key("$ip"));
        let serialized = serde_json::to_string(&payload)
            .unwrap()
            .to_ascii_lowercase();
        for forbidden in [
            "prompt",
            "task_text",
            "arguments",
            "result_text",
            "typed_text",
            "clipboard",
            "screenshot",
            "accessibility_tree",
            "window_title",
            "application_name",
            "file_path",
            "url",
            "raw_error",
            "stack_trace",
            "initialize_payload",
        ] {
            assert!(
                !serialized.contains(forbidden),
                "payload contains {forbidden}: {serialized}"
            );
        }
    }

    #[test]
    fn synthetic_marker_is_explicit_and_common_to_all_events() {
        let _guard = env_lock();
        let mut env = Overrides::new();
        env.set(ENV_TELEMETRY_SYNTHETIC, "true");
        let payload = inspect_event(event::MCP_TOOL_COMPLETED).unwrap();
        assert_eq!(payload["properties"]["is_synthetic"], true);
    }

    #[test]
    fn execution_mode_requires_the_exact_embedded_sentinel() {
        let _guard = env_lock();
        let name = cua_driver_core::EMBEDDED_ENV;
        let mut env = Overrides::new();
        env.unset(name);
        assert_eq!(execution_mode(), "standalone");
        env.set(name, "1");
        assert_eq!(execution_mode(), "embedded");
        env.set(name, "true");
        assert_eq!(execution_mode(), "standalone");
    }

    #[test]
    fn agent_session_aggregate_is_bounded_content_free_and_multi_transport() {
        use cua_driver_core::server::{
            DurationBucket, OutputSizeBucket, OutputType, ToolCompletionObservation, ToolErrorClass,
        };

        let mut state = AgentSessionState::new(
            Transport::McpStdio,
            cua_driver_core::session::SessionClientKind::PythonSdk,
        );
        state.started = std::time::Instant::now() - Duration::from_secs(75);
        state.observe(
            Transport::McpHttp,
            true,
            Some(cua_driver_core::session::CaptureModality::Window),
            &ToolCompletionObservation {
                tool_name: "click".into(),
                operation: cua_driver_core::server::ToolOperation::NotApplicable,
                computer_action: true,
                success: true,
                error_class: ToolErrorClass::None,
                refusal_code: cua_driver_core::server::ToolRefusalCode::None,
                duration_bucket: DurationBucket::Under10Ms,
                output_type: OutputType::Text,
                output_size_bucket: OutputSizeBucket::Under1KiB,
            },
        );
        state.observe(
            Transport::McpHttp,
            false,
            Some(cua_driver_core::session::CaptureModality::Desktop),
            &ToolCompletionObservation {
                tool_name: "get_window_state".into(),
                operation: cua_driver_core::server::ToolOperation::NotApplicable,
                computer_action: false,
                success: false,
                error_class: ToolErrorClass::InternalError,
                refusal_code: cua_driver_core::server::ToolRefusalCode::None,
                duration_bucket: DurationBucket::Ms50To249,
                output_type: OutputType::Empty,
                output_size_bucket: OutputSizeBucket::Empty,
            },
        );
        let properties = state.ended_properties(
            cua_driver_core::session::SessionEndReason::Explicit,
            Some(cua_driver_core::session::CursorOutcomeObservation {
                observed: true,
                enabled: true,
                visible: true,
                theme: cua_driver_core::session::CursorThemeCategory::Custom,
                motion_customized: true,
                active_cursor_count: 3,
            }),
        );
        assert_eq!(properties["duration_bucket"], "1_4min");
        assert_eq!(properties["tool_count_bucket"], "1_4");
        assert_eq!(properties["computer_action_count_bucket"], "1_4");
        assert_eq!(properties["error_count_bucket"], "1");
        assert_eq!(properties["had_successful_tool"], true);
        assert_eq!(properties["had_successful_computer_action"], true);
        assert_eq!(properties["used_browser"], false);
        assert_eq!(properties["browser_refusal_count_bucket"], "0");
        assert_eq!(properties["cursor_theme"], "custom");
        assert_eq!(properties["cursor_motion_customized"], true);
        assert_eq!(properties["multi_cursor_bucket"], "3_5");
        assert_eq!(properties["observed_multiple_transports"], true);
        assert_eq!(properties["client_kind"], "python_sdk");
        assert_eq!(properties["used_window_modality"], true);
        assert_eq!(properties["used_desktop_modality"], true);

        let serialized = serde_json::to_string(&properties)
            .unwrap()
            .to_ascii_lowercase();
        for forbidden in [
            "private-session-id",
            "arguments",
            "selector",
            "typed_text",
            "screenshot",
            "window_title",
            "file_path",
            "raw_error",
        ] {
            assert!(
                !serialized.contains(forbidden),
                "aggregate contains {forbidden}: {serialized}"
            );
        }
    }

    #[test]
    fn browser_refusal_is_bounded_and_not_a_completed_computer_action() {
        use cua_driver_core::server::{
            DurationBucket, OutputSizeBucket, OutputType, ToolCompletionObservation,
            ToolErrorClass, ToolOperation, ToolRefusalCode,
        };

        let outcome = ToolCompletionObservation {
            tool_name: "browser_cdp".into(),
            operation: ToolOperation::BrowserCdp,
            computer_action: true,
            success: true,
            error_class: ToolErrorClass::None,
            refusal_code: ToolRefusalCode::BrowserActionUnavailable,
            duration_bucket: DurationBucket::Ms50To249,
            output_type: OutputType::Text,
            output_size_bucket: OutputSizeBucket::Under1KiB,
        };
        let event_properties = tool_completion_properties(outcome.clone());
        assert_eq!(event_properties["success"], true);
        assert_eq!(event_properties["error_class"], "none");
        assert_eq!(
            event_properties["refusal_code"],
            "browser_action_unavailable"
        );
        assert_eq!(event_properties["operation"], "browser_cdp");

        let mut state = AgentSessionState::new(
            Transport::McpStdio,
            cua_driver_core::session::SessionClientKind::Mcp,
        );
        state.observe(Transport::McpStdio, true, None, &outcome);
        let session_properties =
            state.ended_properties(cua_driver_core::session::SessionEndReason::Explicit, None);
        assert_eq!(session_properties["computer_action_count_bucket"], "0");
        assert_eq!(session_properties["error_count_bucket"], "0");
        assert_eq!(session_properties["browser_refusal_count_bucket"], "1");
        assert_eq!(session_properties["had_successful_tool"], true);
        assert_eq!(session_properties["had_successful_computer_action"], false);
        assert_eq!(session_properties["used_browser"], true);
    }

    #[test]
    fn every_browser_tool_marks_the_session_without_retaining_arguments() {
        use cua_driver_core::server::{
            DurationBucket, OutputSizeBucket, OutputType, ToolCompletionObservation,
            ToolErrorClass, ToolOperation, ToolRefusalCode,
        };

        for (tool_name, operation) in [
            ("get_browser_state", ToolOperation::BrowserBind),
            ("browser_prepare", ToolOperation::BrowserPrepareIsolated),
            ("browser_cdp", ToolOperation::BrowserCdp),
        ] {
            let mut state = AgentSessionState::new(
                Transport::McpStdio,
                cua_driver_core::session::SessionClientKind::Mcp,
            );
            state.observe(
                Transport::McpStdio,
                true,
                None,
                &ToolCompletionObservation {
                    tool_name: tool_name.into(),
                    operation,
                    computer_action: true,
                    success: true,
                    error_class: ToolErrorClass::None,
                    refusal_code: ToolRefusalCode::None,
                    duration_bucket: DurationBucket::Under10Ms,
                    output_type: OutputType::Text,
                    output_size_bucket: OutputSizeBucket::Under1KiB,
                },
            );
            let properties =
                state.ended_properties(cua_driver_core::session::SessionEndReason::Explicit, None);
            assert_eq!(properties["used_browser"], true, "tool={tool_name}");
            assert_eq!(
                properties["had_successful_computer_action"], true,
                "tool={tool_name}"
            );
            let serialized = serde_json::to_string(&properties).unwrap();
            assert!(!serialized.contains("destination_root"));
            assert!(!serialized.contains("prompt_text"));
            assert!(!serialized.contains("file_paths"));
        }
    }

    #[test]
    fn agent_session_buckets_have_fixed_boundaries() {
        for (count, expected) in [
            (0, "0"),
            (1, "1_4"),
            (4, "1_4"),
            (5, "5_19"),
            (19, "5_19"),
            (20, "20_99"),
            (99, "20_99"),
            (100, "gte_100"),
        ] {
            assert_eq!(agent_session_count_bucket(count), expected);
        }
        for (count, expected) in [(0, "0"), (1, "1"), (2, "2_4"), (4, "2_4"), (5, "gte_5")] {
            assert_eq!(agent_session_error_bucket(count), expected);
        }
    }

    #[test]
    fn disabled_agent_session_observation_creates_no_state_or_identity() {
        use cua_driver_core::server::{
            DurationBucket, OutputSizeBucket, OutputType, ToolCompletionObservation,
            ToolErrorClass, ToolOperation, ToolRefusalCode,
        };
        use cua_driver_core::session::{
            SessionDeclaration, SessionObserver, SessionStartObservation, SessionTransport,
        };

        let _guard = env_lock();
        with_isolated_home(|_| {
            set_enabled(false).unwrap();
            let session_id = "private-disabled-session-telemetry-test";
            TelemetryObserver.on_session_started(
                session_id,
                SessionStartObservation {
                    declaration: SessionDeclaration::StartSession,
                    revived: false,
                    transport: SessionTransport::McpStdio,
                    client_kind: cua_driver_core::session::SessionClientKind::Mcp,
                },
            );
            capture_tool_completed(
                ToolCompletionObservation {
                    tool_name: "browser_prepare".into(),
                    operation: ToolOperation::BrowserPrepareExistingProfile,
                    computer_action: false,
                    success: true,
                    error_class: ToolErrorClass::None,
                    refusal_code: ToolRefusalCode::BrowserConsentRevoked,
                    duration_bucket: DurationBucket::Ms50To249,
                    output_type: OutputType::Text,
                    output_size_bucket: OutputSizeBucket::Under1KiB,
                },
                Transport::McpStdio,
            );
            assert!(!AGENT_SESSIONS
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap()
                .contains_key(session_id));
            assert!(read_install_id().is_none());
        });
    }

    #[test]
    fn ci_environment_disables_telemetry_unless_explicitly_overridden() {
        let _guard = env_lock();
        with_isolated_home(|root| {
            let home = root.join(HOME_SUBDIRECTORY);
            assert_eq!(effective_enabled(), (true, "default"));

            for var in ["CI", "GITHUB_ACTIONS", "GITLAB_CI", "BUILDKITE", "CI_NAME"] {
                let mut env = Overrides::new();
                env.set(var, "true");
                assert_eq!(effective_enabled(), (false, "ci"), "var={var}");
            }

            for falsy in ["", " ", "0", "false", "FALSE"] {
                let mut env = Overrides::new();
                env.set("CI", falsy);
                assert_eq!(effective_enabled(), (true, "default"), "falsy={falsy:?}");
            }

            let mut env = Overrides::new();
            env.set("CI", "1");
            set_enabled(true).unwrap();
            assert_eq!(effective_enabled(), (false, "ci"));
            set_enabled(false).unwrap();
            assert_eq!(effective_enabled(), (false, "persisted"));

            env.set(ENV_TELEMETRY_ENABLED, "1");
            assert_eq!(effective_enabled(), (true, "environment"));
            env.unset(ENV_TELEMETRY_ENABLED).set("CUA_TELEMETRY", "1");
            assert_eq!(effective_enabled(), (true, "environment_shared"));
            env.set("DO_NOT_TRACK", "1");
            assert_eq!(effective_enabled(), (false, "do_not_track"));

            env.unset("DO_NOT_TRACK").unset("CUA_TELEMETRY");
            let mut posts = 0usize;
            capture_install_with_poster(|_| {
                posts += 1;
                Ok(200)
            });
            record_cli_completed("call", Some("click"), true, "na", "na", 0, Duration::ZERO);
            assert_eq!(posts, 0);
            assert!(read_install_id().is_none());
            assert!(!home.join(ROLLUP_FILE_NAME).exists());
        });
    }

    #[test]
    fn high_frequency_events_accumulate_locally_without_per_call_sends() {
        use cua_driver_core::protocol::InitializeMetadata;
        use cua_driver_core::server::{
            DurationBucket, OutputSizeBucket, OutputType, ToolCompletionObservation,
            ToolErrorClass, ToolOperation, ToolRefusalCode,
        };
        use cua_driver_core::session::{
            CaptureModality, SessionClientKind, SessionDeclaration, SessionEndReason,
            SessionObserver, SessionStartObservation, SessionTransport,
        };

        let _guard = env_lock();
        with_isolated_home(|root| {
            let home = root.join(HOME_SUBDIRECTORY);
            if let Some(observed) = MCP_SESSION_OBSERVED.get() {
                observed.lock().unwrap().clear();
            }

            record_cli_completed("call", Some("click"), true, "na", "na", 0, Duration::ZERO);
            record_cli_completed("status", None, false, "na", "na", 1, Duration::ZERO);
            record_cli_completed(
                "private-secret-command",
                None,
                false,
                "na",
                "na",
                0,
                Duration::ZERO,
            );
            capture_start(event::SERVE_START_LEGACY, Transport::Daemon);
            capture_mcp_startup_completed(
                "daemon_proxy",
                "already_running",
                true,
                "none",
                Duration::from_millis(5),
            );
            capture_mcp_startup_completed(
                "daemon_proxy",
                "launch_failed",
                false,
                "exec_failed",
                Duration::from_millis(5),
            );
            capture_mcp_session_started(
                InitializeMetadata {
                    client_name: Some("Claude Desktop".into()),
                    client_version: Some("1.2.3".into()),
                    protocol_version: Some("2025-11-25".into()),
                    ..Default::default()
                },
                Transport::McpStdio,
            );
            let click = ToolCompletionObservation {
                tool_name: "click".into(),
                operation: ToolOperation::NotApplicable,
                computer_action: true,
                success: true,
                error_class: ToolErrorClass::None,
                refusal_code: ToolRefusalCode::None,
                duration_bucket: DurationBucket::Under10Ms,
                output_type: OutputType::Text,
                output_size_bucket: OutputSizeBucket::Under1KiB,
            };
            capture_tool_completed(click.clone(), Transport::McpStdio);
            capture_tool_completed(
                ToolCompletionObservation {
                    tool_name: "private/secret/tool".into(),
                    operation: ToolOperation::NotApplicable,
                    computer_action: false,
                    success: false,
                    error_class: ToolErrorClass::UnknownTool,
                    refusal_code: ToolRefusalCode::None,
                    duration_bucket: DurationBucket::Under10Ms,
                    output_type: OutputType::Empty,
                    output_size_bucket: OutputSizeBucket::Empty,
                },
                Transport::McpHttp,
            );
            TelemetryObserver.on_session_started(
                "rollup-test-session",
                SessionStartObservation {
                    declaration: SessionDeclaration::StartSession,
                    revived: false,
                    transport: SessionTransport::McpStdio,
                    client_kind: SessionClientKind::Mcp,
                },
            );
            TelemetryObserver.on_tool_completed(
                "rollup-test-session",
                SessionTransport::McpStdio,
                true,
                Some(CaptureModality::Window),
                &click,
            );
            TelemetryObserver.on_session_ended(
                "rollup-test-session",
                SessionEndReason::Explicit,
                None,
            );
            TelemetryObserver.on_session_started(
                "rollup-test-implicit",
                SessionStartObservation {
                    declaration: SessionDeclaration::ImplicitFirstAction,
                    revived: false,
                    transport: SessionTransport::Daemon,
                    client_kind: SessionClientKind::Cli,
                },
            );
            TelemetryObserver.on_session_ended(
                "rollup-test-implicit",
                SessionEndReason::ProcessExit,
                None,
            );
            capture_update_checked(
                UpdateCheckSource::Cli,
                UpdateCheckOutcome::Available,
                Some("1.2.3"),
                false,
            );
            capture_update_checked(
                UpdateCheckSource::Background,
                UpdateCheckOutcome::Unavailable,
                None,
                false,
            );

            assert_eq!(PENDING_SENDS.load(Ordering::SeqCst), 0);
            let raw = std::fs::read_to_string(home.join(ROLLUP_FILE_NAME)).unwrap();
            assert!(!raw.contains("private-secret-command"));
            assert!(!raw.contains("private/secret/tool"));

            let state: DailyRollupState = serde_json::from_str(&raw).unwrap();
            assert!(state.last_flush_epoch_secs.is_none());
            assert_eq!(state.budget_events_sent, 0);
            assert_eq!(state.counts.cli_commands_total, 3);
            assert_eq!(state.counts.cli_errors_total, 1);
            assert_eq!(state.counts.cli_commands.get("call"), Some(&1));
            assert_eq!(state.counts.cli_commands.get("status"), Some(&1));
            assert_eq!(state.counts.cli_commands.get("other"), Some(&1));
            assert_eq!(state.counts.serve_starts, 1);
            assert_eq!(state.counts.mcp_startups_total, 2);
            assert_eq!(state.counts.mcp_startup_errors, 1);
            assert_eq!(state.counts.mcp_sessions_started, 1);
            assert_eq!(state.counts.mcp_clients.get("claude_code"), Some(&1));
            assert_eq!(state.counts.tool_calls_total, 2);
            assert_eq!(state.counts.tool_errors_total, 1);
            assert_eq!(state.counts.computer_actions_total, 1);
            assert_eq!(state.counts.tool_calls.get("click"), Some(&1));
            assert_eq!(state.counts.tool_calls.get("other"), Some(&1));
            assert_eq!(state.counts.sessions_started, 2);
            assert_eq!(state.counts.sessions_ended, 2);
            assert_eq!(state.counts.sessions_explicit, 1);
            assert_eq!(state.counts.sessions_implicit, 1);
            assert_eq!(state.counts.modalities.get("window"), Some(&1));
            assert_eq!(state.counts.update_checks_total, 2);
            assert_eq!(state.counts.update_checks_available, 1);
            assert_eq!(state.counts.update_checks_unavailable, 1);

            let has_temp_files = std::fs::read_dir(&home)
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().contains(".tmp-"));
            assert!(!has_temp_files);
        });
    }

    #[test]
    fn daily_rollup_flushes_at_most_once_per_24_hours_and_resets_counters() {
        let _guard = env_lock();
        with_isolated_home(|root| {
            let home = root.join(HOME_SUBDIRECTORY);
            std::fs::create_dir_all(&home).unwrap();
            let identity = InstallationIdentity {
                id: uuid::Uuid::new_v4().to_string(),
                persisted: true,
            };
            let t0 = 1_700_000_000u64;
            let sent = std::cell::RefCell::new(Vec::new());
            let mut post = |payload: &Value| {
                sent.borrow_mut().push(payload.clone());
                Ok(200)
            };

            for _ in 0..5 {
                assert!(!record_rollup_for_identity_with(
                    &home,
                    &identity,
                    Transport::Cli,
                    t0,
                    |counts| counts.cli_commands_total += 1,
                    &mut post,
                ));
            }
            assert!(!record_rollup_for_identity_with(
                &home,
                &identity,
                Transport::Cli,
                t0 + DAILY_ROLLUP_INTERVAL_SECS - 1,
                |counts| counts.cli_commands_total += 1,
                &mut post,
            ));
            assert!(sent.borrow().is_empty());

            // Crossing the 24-hour boundary flushes exactly one summary.
            assert!(record_rollup_for_identity_with(
                &home,
                &identity,
                Transport::Cli,
                t0 + DAILY_ROLLUP_INTERVAL_SECS,
                |counts| counts.cli_commands_total += 1,
                &mut post,
            ));
            assert_eq!(sent.borrow().len(), 1);
            {
                let sent_ref = sent.borrow();
                let payload = &sent_ref[0];
                assert_eq!(payload["event"], event::DAILY_SUMMARY);
                assert!(payload.get("timestamp").is_none());
                assert_eq!(payload["properties"]["cli_commands_total"], 7);
                assert_eq!(
                    payload["properties"]["window_duration_secs"],
                    DAILY_ROLLUP_INTERVAL_SECS
                );
                assert_eq!(payload["properties"]["$process_person_profile"], false);
                assert_eq!(payload["properties"]["$geoip_disable"], true);
                assert_eq!(payload["properties"]["id_persisted"], true);
            }

            // Subsequent calls within the next 24 hours do not flush.
            for _ in 0..3 {
                assert!(!record_rollup_for_identity_with(
                    &home,
                    &identity,
                    Transport::Cli,
                    t0 + DAILY_ROLLUP_INTERVAL_SECS + 1,
                    |counts| counts.cli_commands_total += 1,
                    &mut post,
                ));
            }
            assert!(!record_rollup_for_identity_with(
                &home,
                &identity,
                Transport::Cli,
                t0 + 2 * DAILY_ROLLUP_INTERVAL_SECS,
                |counts| counts.cli_commands_total += 1,
                &mut post,
            ));
            assert_eq!(sent.borrow().len(), 1);

            // Second window began at t0 + 24h + 1s, so it flushes at t0 + 48h + 1s.
            assert!(record_rollup_for_identity_with(
                &home,
                &identity,
                Transport::Cli,
                t0 + 2 * DAILY_ROLLUP_INTERVAL_SECS + 1,
                |counts| counts.cli_commands_total += 1,
                &mut post,
            ));
            assert_eq!(sent.borrow().len(), 2);
            assert_eq!(sent.borrow()[1]["properties"]["cli_commands_total"], 5);
        });
    }

    #[test]
    fn failed_daily_rollup_flush_restores_counts_and_backs_off() {
        let _guard = env_lock();
        with_isolated_home(|root| {
            let home = root.join(HOME_SUBDIRECTORY);
            std::fs::create_dir_all(&home).unwrap();
            let identity = InstallationIdentity {
                id: uuid::Uuid::new_v4().to_string(),
                persisted: true,
            };
            let t0 = 1_700_000_000u64;
            let mut fail_post = |_: &Value| Ok(503);

            assert!(!record_rollup_for_identity_with(
                &home,
                &identity,
                Transport::Cli,
                t0,
                |counts| counts.cli_commands_total += 2,
                &mut fail_post,
            ));
            assert!(!record_rollup_for_identity_with(
                &home,
                &identity,
                Transport::Cli,
                t0 + DAILY_ROLLUP_INTERVAL_SECS,
                |counts| counts.cli_commands_total += 3,
                &mut fail_post,
            ));

            let ok_payloads = std::cell::RefCell::new(Vec::new());
            let mut ok_post = |payload: &Value| {
                ok_payloads.borrow_mut().push(payload.clone());
                Ok(200)
            };
            // Inside retry backoff window: accumulate without attempting HTTP.
            assert!(!record_rollup_for_identity_with(
                &home,
                &identity,
                Transport::Cli,
                t0 + DAILY_ROLLUP_INTERVAL_SECS + 10,
                |counts| counts.cli_commands_total += 4,
                &mut ok_post,
            ));
            assert_eq!(ok_payloads.borrow().len(), 0);

            // Once backoff expires, the restored + new counts flush together.
            assert!(record_rollup_for_identity_with(
                &home,
                &identity,
                Transport::Cli,
                t0 + DAILY_ROLLUP_INTERVAL_SECS + DAILY_FLUSH_RETRY_BACKOFF_SECS,
                |counts| counts.cli_commands_total += 1,
                &mut ok_post,
            ));
            assert_eq!(ok_payloads.borrow().len(), 1);
            assert_eq!(
                ok_payloads.borrow()[0]["properties"]["cli_commands_total"],
                10
            );
            let persisted = read_rollup_state(&home);
            assert!(persisted.counts.is_empty());
            assert_eq!(persisted.budget_events_sent, 2);
        });
    }

    #[test]
    fn persistent_daily_cap_limits_all_events_per_install() {
        let _guard = env_lock();
        with_isolated_home(|root| {
            let home = root.join(HOME_SUBDIRECTORY);
            std::fs::create_dir_all(&home).unwrap();
            let identity = InstallationIdentity {
                id: uuid::Uuid::new_v4().to_string(),
                persisted: true,
            };
            let t0 = 1_700_000_000u64;
            let mut emitted = 0u32;

            // 2 lifecycle events count against the shared cap.
            capture_install_for_identity_locked(&home, &identity, t0, &mut |_| {
                emitted += 1;
                Ok(200)
            });
            assert_eq!(emitted, 2);

            // Attempt 20 more bounded events; only 8 more fit under the cap of 10.
            for _ in 0..20 {
                let sent = capture_bounded_with(
                    &home,
                    &identity,
                    event::UPDATE_APPLY_STARTED,
                    Map::new(),
                    Transport::Cli,
                    t0 + 60,
                    |_, _| emitted += 1,
                );
                if emitted < DAILY_EVENT_CAP_PER_INSTALL {
                    assert!(sent);
                }
            }
            assert_eq!(emitted, DAILY_EVENT_CAP_PER_INSTALL);
            assert_eq!(
                read_rollup_state(&home).budget_events_sent,
                DAILY_EVENT_CAP_PER_INSTALL
            );

            // Even a due rollup flush is blocked while the daily cap is exhausted.
            let mut state = read_rollup_state(&home);
            state.window_started_epoch_secs = Some(t0 - DAILY_ROLLUP_INTERVAL_SECS);
            state.counts.cli_commands_total = 42;
            write_rollup_state(&home, &state).unwrap();
            assert!(!record_rollup_for_identity_with(
                &home,
                &identity,
                Transport::Cli,
                t0 + 120,
                |counts| counts.cli_commands_total += 1,
                &mut |_| {
                    emitted += 1;
                    Ok(200)
                },
            ));
            assert_eq!(emitted, DAILY_EVENT_CAP_PER_INSTALL);

            // After 24 hours the budget window rotates and allows sends again.
            assert!(record_rollup_for_identity_with(
                &home,
                &identity,
                Transport::Cli,
                t0 + DAILY_ROLLUP_INTERVAL_SECS,
                |counts| counts.cli_commands_total += 1,
                &mut |_| {
                    emitted += 1;
                    Ok(200)
                },
            ));
            assert_eq!(emitted, DAILY_EVENT_CAP_PER_INSTALL + 1);
            assert_eq!(read_rollup_state(&home).budget_events_sent, 1);
        });
    }

    #[test]
    fn ephemeral_and_read_only_installs_never_emit_telemetry() {
        let _guard = env_lock();
        with_isolated_home(|root| {
            let home = root.join(HOME_SUBDIRECTORY);
            std::fs::create_dir_all(&home).unwrap();
            let ephemeral = InstallationIdentity {
                id: uuid::Uuid::new_v4().to_string(),
                persisted: false,
            };
            let t0 = 1_700_000_000u64;
            let mut emitted = 0usize;

            capture_install_for_identity_locked(&home, &ephemeral, t0, &mut |_| {
                emitted += 1;
                Ok(200)
            });
            assert!(!capture_bounded_with(
                &home,
                &ephemeral,
                event::UPDATE_APPLY_STARTED,
                Map::new(),
                Transport::Cli,
                t0,
                |_, _| emitted += 1,
            ));
            assert!(!record_rollup_for_identity_with(
                &home,
                &ephemeral,
                Transport::Cli,
                t0 + DAILY_ROLLUP_INTERVAL_SECS,
                |counts| counts.cli_commands_total += 1,
                &mut |_| {
                    emitted += 1;
                    Ok(200)
                },
            ));
            assert_eq!(emitted, 0);

            #[cfg(unix)]
            if unsafe { libc::geteuid() } != 0 {
                use std::os::unix::fs::PermissionsExt;
                // Simulate a read-only image with a pre-baked ID and no lifecycle markers.
                let id = uuid::Uuid::new_v4().to_string();
                std::fs::write(home.join(TELEMETRY_ID_FILE_NAME), &id).unwrap();
                std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o555)).unwrap();

                capture_install_with_poster(|_| {
                    emitted += 1;
                    Ok(200)
                });
                let persisted_id = InstallationIdentity {
                    id,
                    persisted: true,
                };
                assert!(!capture_bounded_with(
                    &home,
                    &persisted_id,
                    event::UPDATE_APPLY_STARTED,
                    Map::new(),
                    Transport::Cli,
                    t0,
                    |_, _| emitted += 1,
                ));
                assert!(!record_rollup_for_identity_with(
                    &home,
                    &persisted_id,
                    Transport::Cli,
                    t0,
                    |counts| counts.cli_commands_total += 1,
                    &mut |_| {
                        emitted += 1;
                        Ok(200)
                    },
                ));
                let exe = std::env::current_exe().unwrap();
                assert!(spawn_first_run_registration_worker_with_args(
                    &exe,
                    std::iter::empty::<&std::ffi::OsStr>(),
                )
                .is_none());

                std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o755)).unwrap();
                assert_eq!(emitted, 0);
            }
        });
    }

    #[test]
    fn rollup_map_keys_are_bounded_and_corrupt_file_recovers() {
        let _guard = env_lock();
        with_isolated_home(|root| {
            let home = root.join(HOME_SUBDIRECTORY);
            std::fs::create_dir_all(&home).unwrap();
            let mut map = BTreeMap::new();
            for index in 0..(MAX_ROLLUP_MAP_KEYS + 20) {
                increment_bounded_map(&mut map, &format!("tool_{index}"), 1);
            }
            assert_eq!(map.len(), MAX_ROLLUP_MAP_KEYS);
            assert_eq!(map.values().sum::<u64>(), (MAX_ROLLUP_MAP_KEYS + 20) as u64);
            assert_eq!(map.get("other"), Some(&21));

            // Even if a caller supplies MAX_ROLLUP_MAP_KEYS keys without "other",
            // incrementing another key folds overflow into "other" within the cap.
            let mut full_without_other = BTreeMap::new();
            for index in 0..MAX_ROLLUP_MAP_KEYS {
                full_without_other.insert(format!("k_{index:03}"), 1);
            }
            increment_bounded_map(&mut full_without_other, "extra", 5);
            assert_eq!(full_without_other.len(), MAX_ROLLUP_MAP_KEYS);
            assert_eq!(full_without_other.get("other"), Some(&6));
            assert_eq!(
                full_without_other.values().sum::<u64>(),
                (MAX_ROLLUP_MAP_KEYS + 5) as u64
            );

            // Deserializing an oversized map on disk clamps to MAX_ROLLUP_MAP_KEYS
            // and drops zero-valued entries while preserving the total count.
            let mut raw_state = DailyRollupState::default();
            for index in 0..(MAX_ROLLUP_MAP_KEYS + 40) {
                raw_state
                    .counts
                    .tool_calls
                    .insert(format!("t{index:03}"), 2);
            }
            raw_state.counts.tool_calls.insert("zero_tool".into(), 0);
            std::fs::write(
                home.join(ROLLUP_FILE_NAME),
                serde_json::to_vec(&raw_state).unwrap(),
            )
            .unwrap();
            let loaded = read_rollup_state(&home);
            assert_eq!(loaded.counts.tool_calls.len(), MAX_ROLLUP_MAP_KEYS);
            assert!(loaded.counts.tool_calls.contains_key("other"));
            assert!(!loaded.counts.tool_calls.contains_key("zero_tool"));
            assert_eq!(
                loaded.counts.tool_calls.values().sum::<u64>(),
                ((MAX_ROLLUP_MAP_KEYS + 40) * 2) as u64
            );

            // Oversized files exceeding MAX_ROLLUP_FILE_BYTES fail closed.
            let mut oversized = vec![b' '; (MAX_ROLLUP_FILE_BYTES as usize) + 16];
            oversized[0] = b'{';
            oversized[1] = b'}';
            std::fs::write(home.join(ROLLUP_FILE_NAME), &oversized).unwrap();
            assert!(load_rollup_state(&home).is_err());
            assert_eq!(read_rollup_state(&home), DailyRollupState::default());

            std::fs::write(home.join(ROLLUP_FILE_NAME), "{not-valid-json").unwrap();
            assert!(
                update_rollup_and_claim_flush(&home, 1_700_000_000, |counts| {
                    counts.cli_commands_total += 1;
                })
                .is_none()
            );
            assert_eq!(read_rollup_state(&home).counts.cli_commands_total, 1);
        });
    }

    #[test]
    fn all_inspectable_events_disable_person_profiles_and_geoip() {
        let _guard = env_lock();
        assert!(INSPECTABLE_EVENTS.contains(&event::DAILY_SUMMARY));
        for event_name in INSPECTABLE_EVENTS {
            assert_ne!(*event_name, "$identify");
            let payload = inspect_event(event_name).unwrap();
            assert!(payload.get("timestamp").is_none(), "event={event_name}");
            let properties = payload["properties"].as_object().unwrap();
            assert_eq!(
                properties.get("$process_person_profile"),
                Some(&Value::Bool(false)),
                "event={event_name}"
            );
            assert_eq!(
                properties.get("$geoip_disable"),
                Some(&Value::Bool(true)),
                "event={event_name}"
            );
            for forbidden in ["$identify", "$set", "$set_once", "$ip"] {
                assert!(
                    !properties.contains_key(forbidden),
                    "event={event_name} contains {forbidden}"
                );
            }
        }
    }

    #[test]
    fn concurrent_rollup_updates_preserve_every_increment() {
        let _guard = env_lock();
        with_isolated_home(|root| {
            let home = Arc::new(root.join(HOME_SUBDIRECTORY));
            std::fs::create_dir_all(home.as_ref()).unwrap();
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let home = Arc::clone(&home);
                    std::thread::spawn(move || {
                        for _ in 0..10 {
                            let deadline = Instant::now() + Duration::from_secs(10);
                            let mut applied = false;
                            while !applied {
                                assert!(
                                    Instant::now() < deadline,
                                    "timed out waiting to apply concurrent rollup increment"
                                );
                                assert!(update_rollup_and_claim_flush(
                                    home.as_ref(),
                                    1_700_000_000,
                                    |counts| {
                                        counts.cli_commands_total += 1;
                                        applied = true;
                                    },
                                )
                                .is_none());
                            }
                        }
                    })
                })
                .collect();
            for handle in handles {
                handle.join().unwrap();
            }
            assert_eq!(
                read_rollup_state(home.as_ref()).counts.cli_commands_total,
                80
            );
        });
    }

    #[test]
    fn rollup_update_skips_promptly_when_lock_is_held() {
        let _guard = env_lock();
        with_isolated_home(|root| {
            let home = root.join(HOME_SUBDIRECTORY);
            std::fs::create_dir_all(&home).unwrap();
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let lock_home = home.clone();
            let holder = std::thread::spawn(move || {
                let lock = open_lock_file(&lock_home, ROLLUP_LOCK_FILE_NAME).unwrap();
                lock.lock().unwrap();
                ready_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
            });
            ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();

            let started = Instant::now();
            let mut mutated = false;
            let pending = update_rollup_and_claim_flush(&home, 1_700_000_000, |counts| {
                mutated = true;
                counts.cli_commands_total += 1;
            });
            let elapsed = started.elapsed();

            let _ = release_tx.send(());
            holder.join().unwrap();

            assert!(pending.is_none());
            assert!(!mutated);
            assert!(
                elapsed < Duration::from_secs(1),
                "expected bounded non-blocking lock attempt, took {elapsed:?}"
            );
            assert!(!home.join(ROLLUP_FILE_NAME).exists());

            // Once the lock is released, subsequent updates succeed normally.
            assert!(
                update_rollup_and_claim_flush(&home, 1_700_000_000, |counts| {
                    counts.cli_commands_total += 1;
                })
                .is_none()
            );
            assert_eq!(read_rollup_state(&home).counts.cli_commands_total, 1);
        });
    }

    #[test]
    fn rollup_counts_persist_until_confirmed_2xx_and_preserve_in_flight_increments() {
        let _guard = env_lock();
        with_isolated_home(|root| {
            let home = root.join(HOME_SUBDIRECTORY);
            std::fs::create_dir_all(&home).unwrap();
            let identity = InstallationIdentity {
                id: uuid::Uuid::new_v4().to_string(),
                persisted: true,
            };
            let t0 = 1_700_000_000u64;
            let t1 = t0 + DAILY_ROLLUP_INTERVAL_SECS;

            assert!(update_rollup_and_claim_flush(&home, t0, |counts| {
                counts.cli_commands_total += 3;
                increment_bounded_map(&mut counts.cli_commands, "call", 3);
                counts.tool_calls_total += 2;
                increment_bounded_map(&mut counts.tool_calls, "click", 2);
            })
            .is_none());

            // Claim a flush and simulate process exit/timeout before any HTTP response.
            let aborted = update_rollup_and_claim_flush(&home, t1, |counts| {
                counts.cli_commands_total += 2;
                increment_bounded_map(&mut counts.cli_commands, "call", 2);
            })
            .expect("flush must be claimed after 24h");
            assert_eq!(aborted.counts.cli_commands_total, 5);
            assert_eq!(aborted.counts.cli_commands.get("call"), Some(&5));
            drop(aborted);

            let after_abort = read_rollup_state(&home);
            assert_eq!(after_abort.counts.cli_commands_total, 5);
            assert_eq!(after_abort.counts.cli_commands.get("call"), Some(&5));
            assert_eq!(after_abort.counts.tool_calls_total, 2);
            assert_eq!(after_abort.counts.tool_calls.get("click"), Some(&2));
            assert_eq!(after_abort.last_flush_epoch_secs, None);
            assert_eq!(after_abort.last_flush_attempt_epoch_secs, Some(t1));
            assert_eq!(after_abort.window_started_epoch_secs, Some(t0));
            assert_eq!(after_abort.budget_events_sent, 1);

            // Within the 1h retry backoff, new increments accumulate without re-claiming.
            assert!(update_rollup_and_claim_flush(&home, t1 + 60, |counts| {
                counts.cli_commands_total += 1;
            })
            .is_none());
            assert_eq!(read_rollup_state(&home).counts.cli_commands_total, 6);

            // Non-2xx response leaves all counts intact and advances attempt timestamp only.
            let t2 = t1 + DAILY_FLUSH_RETRY_BACKOFF_SECS;
            assert!(!record_rollup_for_identity_with(
                &home,
                &identity,
                Transport::Cli,
                t2,
                |counts| counts.cli_commands_total += 1,
                &mut |_| Ok(500),
            ));
            let after_error = read_rollup_state(&home);
            assert_eq!(after_error.counts.cli_commands_total, 7);
            assert_eq!(after_error.last_flush_epoch_secs, None);
            assert_eq!(after_error.last_flush_attempt_epoch_secs, Some(t2));
            assert_eq!(after_error.budget_events_sent, 2);

            // After backoff expires, claim flush and record concurrent increments during flight.
            let t3 = t2 + DAILY_FLUSH_RETRY_BACKOFF_SECS;
            let in_flight = update_rollup_and_claim_flush(&home, t3, |counts| {
                counts.cli_commands_total += 1;
                increment_bounded_map(&mut counts.cli_commands, "call", 1);
            })
            .expect("flush must be claimed after backoff");
            assert_eq!(in_flight.counts.cli_commands_total, 8);
            assert_eq!(in_flight.counts.cli_commands.get("call"), Some(&6));

            assert!(update_rollup_and_claim_flush(&home, t3 + 1, |counts| {
                counts.cli_commands_total += 4;
                increment_bounded_map(&mut counts.cli_commands, "call", 1);
                increment_bounded_map(&mut counts.cli_commands, "status", 3);
                counts.tool_calls_total += 1;
                increment_bounded_map(&mut counts.tool_calls, "type_text", 1);
            })
            .is_none());

            // Confirming 2xx subtracts only the claimed snapshot and removes zeroed keys.
            commit_rollup_flush(&home, &in_flight, t3);
            let after_commit = read_rollup_state(&home);
            assert_eq!(after_commit.counts.cli_commands_total, 4);
            assert_eq!(after_commit.counts.cli_commands.get("call"), Some(&1));
            assert_eq!(after_commit.counts.cli_commands.get("status"), Some(&3));
            assert_eq!(after_commit.counts.tool_calls_total, 1);
            assert!(!after_commit.counts.tool_calls.contains_key("click"));
            assert_eq!(after_commit.counts.tool_calls.get("type_text"), Some(&1));
            assert_eq!(after_commit.last_flush_epoch_secs, Some(t3));
            assert_eq!(after_commit.last_flush_attempt_epoch_secs, None);
            assert_eq!(after_commit.window_started_epoch_secs, Some(t3));

            // Duplicate confirmation is a no-op.
            commit_rollup_flush(&home, &in_flight, t3);
            assert_eq!(read_rollup_state(&home).counts.cli_commands_total, 4);

            // reset-id while a flush is in flight ignores the stale 2xx confirmation.
            let t4 = t3 + DAILY_ROLLUP_INTERVAL_SECS;
            let stale = update_rollup_and_claim_flush(&home, t4, |counts| {
                counts.cli_commands_total += 1;
            })
            .expect("flush due after 24h");
            reset_id_in_homes(&home, None).unwrap();
            assert!(!home.join(ROLLUP_FILE_NAME).exists());
            commit_rollup_flush(&home, &stale, t4);
            assert!(!home.join(ROLLUP_FILE_NAME).exists());
            assert!(update_rollup_and_claim_flush(&home, t4 + 1, |counts| {
                counts.cli_commands_total += 2;
            })
            .is_none());
            commit_rollup_flush(&home, &stale, t4);
            assert_eq!(read_rollup_state(&home).counts.cli_commands_total, 2);
        });
    }

    #[cfg(unix)]
    #[test]
    fn rollup_refuses_symlinks_and_fifos_and_sets_private_mode() {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::{symlink, FileTypeExt as _, PermissionsExt as _};

        let _guard = env_lock();
        let has_temp_files = |dir: &Path| {
            std::fs::read_dir(dir)
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
        };
        let identity = InstallationIdentity {
            id: uuid::Uuid::new_v4().to_string(),
            persisted: true,
        };
        let t0 = 1_700_000_000u64;
        let t1 = t0 + DAILY_ROLLUP_INTERVAL_SECS;
        let mut due_state = DailyRollupState {
            window_started_epoch_secs: Some(t0),
            ..DailyRollupState::default()
        };
        due_state.counts.cli_commands_total = 99;
        let due_json = serde_json::to_vec(&due_state).unwrap();

        with_isolated_home(|root| {
            // 1. Existing symlink at .telemetry_rollup.lock
            let home1 = root.join("case-lock-existing");
            std::fs::create_dir_all(&home1).unwrap();
            let lock_target = root.join("lock-target.txt");
            std::fs::write(&lock_target, b"keep-lock-target").unwrap();
            symlink(&lock_target, home1.join(ROLLUP_LOCK_FILE_NAME)).unwrap();
            assert!(open_lock_file(&home1, ROLLUP_LOCK_FILE_NAME).is_err());
            assert!(!has_daily_budget_available(&home1, t1));
            assert!(!reserve_daily_budget(&home1, t1));
            let mut posts = 0usize;
            assert!(!record_rollup_for_identity_with(
                &home1,
                &identity,
                Transport::Cli,
                t1,
                |counts| counts.cli_commands_total += 1,
                &mut |_| {
                    posts += 1;
                    Ok(200)
                },
            ));
            assert_eq!(posts, 0);
            assert_eq!(std::fs::read(&lock_target).unwrap(), b"keep-lock-target");
            assert!(home1
                .join(ROLLUP_LOCK_FILE_NAME)
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink());
            assert!(!has_temp_files(&home1));

            // 2. Dangling symlink at .telemetry_rollup.lock
            let home2 = root.join("case-lock-dangling");
            std::fs::create_dir_all(&home2).unwrap();
            let missing_lock_target = root.join("missing-lock-target.txt");
            symlink(&missing_lock_target, home2.join(ROLLUP_LOCK_FILE_NAME)).unwrap();
            assert!(open_lock_file(&home2, ROLLUP_LOCK_FILE_NAME).is_err());
            assert!(!record_rollup_for_identity_with(
                &home2,
                &identity,
                Transport::Cli,
                t1,
                |counts| counts.cli_commands_total += 1,
                &mut |_| {
                    posts += 1;
                    Ok(200)
                },
            ));
            assert_eq!(posts, 0);
            assert!(missing_lock_target.symlink_metadata().is_err());
            assert!(home2
                .join(ROLLUP_LOCK_FILE_NAME)
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink());

            // 3. Existing symlink at telemetry_rollup.json (pointing to flush-due state)
            let home3 = root.join("case-rollup-existing");
            std::fs::create_dir_all(&home3).unwrap();
            let rollup_target = root.join("rollup-target.json");
            std::fs::write(&rollup_target, &due_json).unwrap();
            symlink(&rollup_target, home3.join(ROLLUP_FILE_NAME)).unwrap();
            assert!(load_rollup_state(&home3).is_err());
            assert!(write_json_atomic(&home3.join(ROLLUP_FILE_NAME), &due_state).is_err());
            assert!(!has_daily_budget_available(&home3, t1));
            assert!(!reserve_daily_budget(&home3, t1));
            assert!(!record_rollup_for_identity_with(
                &home3,
                &identity,
                Transport::Cli,
                t1,
                |counts| counts.cli_commands_total += 1,
                &mut |_| {
                    posts += 1;
                    Ok(200)
                },
            ));
            assert_eq!(posts, 0);
            assert_eq!(std::fs::read(&rollup_target).unwrap(), due_json);
            assert!(home3
                .join(ROLLUP_FILE_NAME)
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink());
            assert!(!has_temp_files(&home3));

            // 4. Dangling symlink at telemetry_rollup.json
            let home4 = root.join("case-rollup-dangling");
            std::fs::create_dir_all(&home4).unwrap();
            let missing_rollup_target = root.join("missing-rollup-target.json");
            symlink(&missing_rollup_target, home4.join(ROLLUP_FILE_NAME)).unwrap();
            assert!(load_rollup_state(&home4).is_err());
            assert!(write_json_atomic(&home4.join(ROLLUP_FILE_NAME), &due_state).is_err());
            assert!(!record_rollup_for_identity_with(
                &home4,
                &identity,
                Transport::Cli,
                t1,
                |counts| counts.cli_commands_total += 1,
                &mut |_| {
                    posts += 1;
                    Ok(200)
                },
            ));
            assert_eq!(posts, 0);
            assert!(missing_rollup_target.symlink_metadata().is_err());
            assert!(home4
                .join(ROLLUP_FILE_NAME)
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink());
            assert!(!has_temp_files(&home4));

            // 5. FIFOs at telemetry_rollup.json and .telemetry_rollup.lock fail closed without blocking
            let home5 = root.join("case-fifo");
            std::fs::create_dir_all(&home5).unwrap();
            let rollup_fifo = home5.join(ROLLUP_FILE_NAME);
            let c_rollup_fifo = std::ffi::CString::new(rollup_fifo.as_os_str().as_bytes()).unwrap();
            assert_eq!(
                unsafe { libc::mkfifo(c_rollup_fifo.as_ptr(), 0o600 as libc::mode_t) },
                0
            );
            assert!(load_rollup_state(&home5).is_err());
            assert!(write_json_atomic(&rollup_fifo, &due_state).is_err());
            assert!(rollup_fifo
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_fifo());
            assert!(!has_temp_files(&home5));

            let lock_fifo = home5.join(ROLLUP_LOCK_FILE_NAME);
            let c_lock_fifo = std::ffi::CString::new(lock_fifo.as_os_str().as_bytes()).unwrap();
            assert_eq!(
                unsafe { libc::mkfifo(c_lock_fifo.as_ptr(), 0o600 as libc::mode_t) },
                0
            );
            assert!(open_lock_file(&home5, ROLLUP_LOCK_FILE_NAME).is_err());
            assert!(lock_fifo.symlink_metadata().unwrap().file_type().is_fifo());

            // 6. Newly created lock and rollup files use 0600 permissions
            let home6 = root.join("case-mode");
            assert!(update_rollup_and_claim_flush(&home6, t0, |counts| {
                counts.cli_commands_total += 1;
            })
            .is_none());
            let lock_mode = home6
                .join(ROLLUP_LOCK_FILE_NAME)
                .symlink_metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let rollup_mode = home6
                .join(ROLLUP_FILE_NAME)
                .symlink_metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(lock_mode, 0o600);
            assert_eq!(rollup_mode, 0o600);
        });
    }

    #[test]
    fn http_tool_completion_reaches_the_final_payload_as_mcp_http() {
        use cua_driver_core::server::{
            DurationBucket, OutputSizeBucket, OutputType, ToolCompletionObservation, ToolErrorClass,
        };

        let properties = tool_completion_properties(ToolCompletionObservation {
            tool_name: "click".into(),
            operation: cua_driver_core::server::ToolOperation::NotApplicable,
            computer_action: true,
            success: true,
            error_class: ToolErrorClass::None,
            refusal_code: cua_driver_core::server::ToolRefusalCode::None,
            duration_bucket: DurationBucket::Under10Ms,
            output_type: OutputType::Text,
            output_size_bucket: OutputSizeBucket::Under1KiB,
        });
        let payload = build_payload(
            event::MCP_TOOL_COMPLETED,
            &properties,
            &InstallationIdentity {
                id: "test-id".into(),
                persisted: true,
            },
            Transport::McpHttp,
        );

        assert_eq!(payload["properties"]["transport"], "mcp_http");
        assert_eq!(payload["properties"]["tool_name"], "click");
        assert_eq!(payload["properties"]["operation"], "not_applicable");
        assert_eq!(payload["properties"]["computer_action"], true);
        assert_eq!(payload["properties"]["success"], true);
    }

    #[test]
    fn compound_tool_operation_reaches_payload_as_a_fixed_value() {
        use cua_driver_core::server::{
            DurationBucket, OutputSizeBucket, OutputType, ToolCompletionObservation,
            ToolErrorClass, ToolOperation,
        };
        let properties = tool_completion_properties(ToolCompletionObservation {
            tool_name: "browser_cdp".into(),
            operation: ToolOperation::BrowserCdp,
            computer_action: true,
            success: true,
            error_class: ToolErrorClass::None,
            refusal_code: cua_driver_core::server::ToolRefusalCode::None,
            duration_bucket: DurationBucket::Under10Ms,
            output_type: OutputType::Text,
            output_size_bucket: OutputSizeBucket::Under1KiB,
        });
        assert_eq!(properties["operation"], "browser_cdp");
        assert_eq!(properties["computer_action"], true);
        let serialized = serde_json::to_string(&properties).unwrap();
        for forbidden in ["selector", "private typed text", "script"] {
            assert!(!serialized.contains(forbidden));
        }
    }

    #[test]
    fn cli_tool_names_are_fixed_and_content_free() {
        assert_eq!(fixed_tool_name("click"), "click");
        assert_eq!(fixed_tool_name("../../private/secret"), "other");
        assert_eq!(fixed_tool_name("https://example.com/private"), "other");
    }

    #[test]
    fn cli_operations_and_client_kinds_are_revalidated_in_the_worker() {
        assert_eq!(fixed_cli_operation("recording", "start"), "start");
        assert_eq!(fixed_cli_operation("recording", "/private/path"), "other");
        assert_eq!(fixed_cli_operation("doctor", "start"), "not_applicable");
        assert_eq!(
            fixed_cli_client_kind("mcp_config", "claude_code"),
            "claude_code"
        );
        assert_eq!(
            fixed_cli_client_kind("mcp_config", "deepseek_harness"),
            "deepseek_harness"
        );
        assert_eq!(
            fixed_cli_client_kind("mcp_config", "/private/client"),
            "other"
        );
        assert_eq!(
            fixed_cli_client_kind("doctor", "claude_code"),
            "not_applicable"
        );
    }

    #[test]
    fn process_session_id_is_stable_and_not_written_to_disk() {
        let _guard = env_lock();
        with_isolated_home(|root| {
            assert_eq!(process_session_id(), process_session_id());
            let on_disk = std::fs::read_dir(root.join(HOME_SUBDIRECTORY))
                .ok()
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().contains("session"));
            assert!(!on_disk);
        });
    }

    #[test]
    fn release_version_is_bounded_and_safe_for_payloads_and_marker_paths() {
        let _guard = env_lock();
        let mut env = Overrides::new();
        env.set(
            ENV_RELEASE_VERSION,
            "v1.2.3/../../private path?token=secret-and-more",
        );
        assert_eq!(release_version(), current_product_version());
        assert!(!release_version().contains("secret"));
    }

    #[test]
    fn cli_duration_buckets_have_fixed_boundaries() {
        assert_eq!(duration_bucket(Duration::from_millis(99)), "lt_100ms");
        assert_eq!(duration_bucket(Duration::from_millis(100)), "100_499ms");
        assert_eq!(duration_bucket(Duration::from_millis(500)), "500ms_1_999ms");
        assert_eq!(duration_bucket(Duration::from_secs(2)), "2s_9_999ms");
        assert_eq!(duration_bucket(Duration::from_secs(10)), "gte_10s");
    }

    #[test]
    fn release_versions_accept_strict_semver_and_drop_leading_v() {
        assert_eq!(strict_release_version("v1.2.3"), Some("1.2.3".into()));
        assert_eq!(
            strict_release_version("1.2.3-rc.1"),
            Some("1.2.3-rc.1".into())
        );
        assert_eq!(strict_release_version("1.2"), None);
        assert_eq!(strict_release_version("1.2.3+private"), None);
    }

    #[test]
    fn reported_models_are_coarse_fixed_categories() {
        assert_eq!(normalize_model(Some("claude-opus-4-1")), "claude_opus");
        assert_eq!(normalize_model(Some("gpt-5.2-codex")), "gpt_5");
        assert_eq!(normalize_model(Some("gpt-private_secret")), "custom");
        assert!(!normalize_model(Some("gpt-private_secret")).contains("secret"));
    }

    #[test]
    fn pending_send_flush_waits_for_bounded_delivery() {
        let _guard = env_lock();
        assert_eq!(PENDING_SENDS.load(Ordering::SeqCst), 0);
        PENDING_SENDS.fetch_add(1, Ordering::SeqCst);
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(20));
            finish_pending_send();
        });
        flush_pending(Duration::from_secs(1));
        assert_eq!(PENDING_SENDS.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn legacy_worker_hooks_exit_cleanly_without_creating_state() {
        let _guard = env_lock();
        with_isolated_home(|root| {
            let home = root.join(HOME_SUBDIRECTORY);
            let mut env = Overrides::new();
            env.unset(ENV_CLI_COMPLETION_WORKER)
                .unset(ENV_UPDATE_EVENT_WORKER);
            assert!(!run_cli_completion_worker_if_requested());
            assert!(!run_update_event_worker_if_requested());

            env.set(ENV_CLI_COMPLETION_WORKER, "1")
                .set(ENV_UPDATE_EVENT_WORKER, "1");
            assert!(run_cli_completion_worker_if_requested());
            assert!(run_update_event_worker_if_requested());
            assert_eq!(PENDING_SENDS.load(Ordering::SeqCst), 0);
            assert!(read_install_id().is_none());
            assert!(!home.join(ROLLUP_FILE_NAME).exists());
        });
    }

    #[test]
    fn cli_command_values_are_fixed() {
        assert_eq!(fixed_cli_command("call"), "call");
        assert_eq!(fixed_cli_command("private-customer-command"), "other");
    }

    #[cfg(windows)]
    const TEST_DETACHED_PARENT_MARKER: &str = "CUA_TELEMETRY_DETACHED_PARENT_MARKER";
    #[cfg(windows)]
    const TEST_DETACHED_UNICODE_MARKER: &str = "CUA_TELEMETRY_DETACHED_UNICODE_MARKER";

    #[cfg(windows)]
    #[test]
    fn detached_telemetry_worker_grandchild() {
        if std::env::var(ENV_LIFECYCLE_WORKER).ok().as_deref() != Some("1") {
            return;
        }
        let Some(root) = std::env::var_os(TEST_CHILD_ROOT).map(PathBuf::from) else {
            return;
        };
        let observed = [
            std::env::var(ENV_LIFECYCLE_WORKER).unwrap_or_default(),
            std::env::var(TEST_DETACHED_PARENT_MARKER).unwrap_or_default(),
            std::env::var(TEST_DETACHED_UNICODE_MARKER).unwrap_or_default(),
        ]
        .join("|");
        std::fs::write(root.join("grandchild-env.txt"), observed).expect("write grandchild env");
        std::fs::write(
            root.join("grandchild-ready"),
            std::process::id().to_string(),
        )
        .expect("signal grandchild ready");
        let _ = wait_for_path(&root.join("grandchild-release"), Duration::from_secs(20));
    }

    #[cfg(windows)]
    #[test]
    fn detached_telemetry_worker_middle() {
        if std::env::var(TEST_CHILD_KIND).ok().as_deref() != Some("detached-worker-middle") {
            return;
        }
        let root = PathBuf::from(std::env::var_os(TEST_CHILD_ROOT).expect("middle root"));
        let exe = std::env::current_exe().expect("current test exe");
        if let Some(pid) = spawn_first_run_registration_worker_with_args(
            &exe,
            [
                "telemetry::tests::detached_telemetry_worker_grandchild",
                "--exact",
                "--nocapture",
            ],
        ) {
            std::fs::write(root.join("grandchild-pid"), pid.to_string())
                .expect("write grandchild pid");
            assert!(
                wait_for_path(&root.join("grandchild-ready"), Duration::from_secs(15)),
                "detached telemetry grandchild never became ready"
            );
        }
        println!("TELEMETRY_MIDDLE_STDOUT");
        eprintln!("TELEMETRY_MIDDLE_STDERR");
        std::process::exit(7);
    }

    #[cfg(windows)]
    #[test]
    fn detached_telemetry_worker_releases_caller_pipes_while_worker_is_alive() {
        use std::io::Read as _;
        use std::process::Stdio;
        use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows::Win32::System::Threading::{
            OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
        };

        struct Cleanup {
            root: PathBuf,
            middle: Option<Child>,
            worker_handle: Option<HANDLE>,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                if let Some(mut middle) = self.middle.take() {
                    let _ = middle.kill();
                    let _ = middle.wait();
                }
                let _ = std::fs::write(self.root.join("grandchild-release"), "1");
                if let Some(handle) = self.worker_handle.take() {
                    let _ = unsafe { WaitForSingleObject(handle, 5_000) };
                    let _ = unsafe { CloseHandle(handle) };
                }
            }
        }

        fn run_middle(
            root: &Path,
            cleanup: &mut Cleanup,
        ) -> (std::process::ExitStatus, String, String) {
            let mut cmd = Command::new(std::env::current_exe().expect("current test exe"));
            Overrides::apply(&mut cmd);
            cmd.args([
                "telemetry::tests::detached_telemetry_worker_middle",
                "--exact",
                "--nocapture",
            ])
            .env(TEST_CHILD_KIND, "detached-worker-middle")
            .env(TEST_CHILD_ROOT, root)
            .env(TEST_DETACHED_PARENT_MARKER, "parent-kept")
            .env(TEST_DETACHED_UNICODE_MARKER, "한글-부모값")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

            let mut middle = cmd.spawn().expect("spawn telemetry middle helper");
            let mut out_pipe = middle.stdout.take().expect("piped stdout");
            let mut err_pipe = middle.stderr.take().expect("piped stderr");
            let out_t = std::thread::spawn(move || {
                let mut s = String::new();
                out_pipe.read_to_string(&mut s).expect("read stdout");
                s
            });
            let err_t = std::thread::spawn(move || {
                let mut s = String::new();
                err_pipe.read_to_string(&mut s).expect("read stderr");
                s
            });
            let (tx, rx) = std::sync::mpsc::channel();
            let drain = std::thread::spawn(move || {
                let _ = tx.send((
                    out_t.join().expect("join stdout"),
                    err_t.join().expect("join stderr"),
                ));
            });

            cleanup.middle = Some(middle);
            let status = wait_for_child(
                cleanup.middle.as_mut().expect("middle"),
                Duration::from_secs(15),
            )
            .expect("middle process timed out");
            cleanup.middle = None;

            let (stdout, stderr) = rx
                .recv_timeout(Duration::from_secs(5))
                .expect("caller pipes hung while detached telemetry worker was still alive");
            drain.join().expect("join drain");
            (status, stdout, stderr)
        }

        let _guard = env_lock();
        with_isolated_home(|root| {
            let mut cleanup = Cleanup {
                root: root.to_path_buf(),
                middle: None,
                worker_handle: None,
            };
            let (status, stdout, stderr) = run_middle(root, &mut cleanup);
            assert_eq!(status.code(), Some(7));
            assert!(stdout.contains("TELEMETRY_MIDDLE_STDOUT"));
            assert!(stderr.contains("TELEMETRY_MIDDLE_STDERR"));

            let pid: u32 = std::fs::read_to_string(root.join("grandchild-pid"))
                .expect("grandchild never became ready")
                .trim()
                .parse()
                .expect("parse grandchild pid");
            let ready_pid: u32 = std::fs::read_to_string(root.join("grandchild-ready"))
                .expect("grandchild never became ready")
                .trim()
                .parse()
                .expect("parse ready pid");
            assert_eq!(ready_pid, pid);

            let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }
                .expect("open detached grandchild");
            cleanup.worker_handle = Some(handle);
            assert_eq!(
                unsafe { WaitForSingleObject(handle, 0) },
                WAIT_TIMEOUT,
                "grandchild must still be alive when caller observes EOF"
            );
            assert_eq!(
                std::fs::read_to_string(root.join("grandchild-env.txt")).unwrap(),
                "1|parent-kept|한글-부모값"
            );
            let _ = std::fs::write(root.join("grandchild-release"), "1");
            assert_eq!(unsafe { WaitForSingleObject(handle, 5_000) }, WAIT_OBJECT_0);
        });

        with_isolated_home(|root| {
            let mut opt_out = Overrides::new();
            opt_out.set("DO_NOT_TRACK", "1");
            let mut cleanup = Cleanup {
                root: root.to_path_buf(),
                middle: None,
                worker_handle: None,
            };
            let (status, stdout, stderr) = run_middle(root, &mut cleanup);
            assert_eq!(status.code(), Some(7));
            assert!(stdout.contains("TELEMETRY_MIDDLE_STDOUT"));
            assert!(stderr.contains("TELEMETRY_MIDDLE_STDERR"));
            assert!(
                !root.join("grandchild-pid").exists() && !root.join("grandchild-ready").exists(),
                "opted-out run must not spawn detached worker"
            );
            drop(opt_out);
        });
    }
}

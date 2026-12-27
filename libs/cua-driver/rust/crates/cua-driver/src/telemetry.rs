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

mod lifecycle;
mod rollup;
mod store;
#[cfg(test)]
mod tests;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, OnceLock};
use std::time::Duration;

use cua_driver_core::server::{ToolCompletionObservation, ToolErrorClass};
use cua_driver_core::session::{
    CaptureModality, CursorOutcomeObservation, SessionDeclaration, SessionEndReason,
    SessionStartObservation, SessionTransport,
};
use serde::Serialize;
use serde_json::{json, Map, Value};

pub use lifecycle::capture_install;
pub(crate) use lifecycle::{
    run_lifecycle_worker_if_requested, spawn_first_run_registration_worker,
};
use rollup::{
    bump, commit_rollup_flush, increment_bounded_map, reserve_daily_budget,
    update_rollup_and_claim_flush, PendingRollupFlush, RollupCounts,
};
use store::{
    get_or_create_install_id, marker_path, persisted_enabled, read_install_id, release_marker_path,
    telemetry_home_dir, InstallationIdentity,
};

const POSTHOG_CAPTURE_URL: &str = "https://eu.i.posthog.com/capture/";
const POSTHOG_API_KEY: &str = "phc_eSkLnbLxsnYFaXksif1ksbrNzYlJShr35miFLDppF14";
const POSTHOG_TIMEOUT: Duration = Duration::from_secs(3);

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
pub(crate) enum UpdateCheckOutcome {
    UpToDate,
    Available,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UpdateApplyOutcome {
    Installed,
    AlreadyCurrent,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UpdateFailureClass {
    None,
    CheckFailed,
    InstallerExit,
    InstallerLaunch,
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

impl From<SessionTransport> for Transport {
    fn from(transport: SessionTransport) -> Self {
        match transport {
            SessionTransport::Cli => Self::Cli,
            SessionTransport::Daemon => Self::Daemon,
            SessionTransport::McpStdio => Self::McpStdio,
            SessionTransport::McpHttp => Self::McpHttp,
        }
    }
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
    let recorded = |marker: Option<PathBuf>| marker.is_some_and(|path| path.exists());
    TelemetryStatus {
        enabled,
        source,
        installation_id_present: id.is_some(),
        installation_id: id.map(|id| format!("{}…", id.chars().take(8).collect::<String>())),
        registration_recorded: recorded(marker_path(store::INSTALLATION_RECORDED_FILE_NAME)),
        current_release_recorded: recorded(release_marker_path(current_product_version())),
    }
}

// ── `cua-driver telemetry` ───────────────────────────────────────────────

pub fn run_set_enabled(enabled: bool) {
    let verb = if enabled { "enable" } else { "disable" };
    if let Err(error) = store::set_enabled(enabled) {
        eprintln!("cua-driver: failed to {verb} telemetry: {error}");
        crate::cli::exit(1);
    }
    println!(
        "{}",
        if enabled {
            "Telemetry enabled. The retained installation ID will be reused."
        } else {
            "Telemetry disabled. The local installation ID was retained; run `cua-driver telemetry reset-id` to erase it."
        }
    );
}

pub fn run_status(json: bool) {
    let status = status();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&status).expect("serialize telemetry status")
        );
        return;
    }
    let enabled = if status.enabled {
        "enabled"
    } else {
        "disabled"
    };
    println!("Telemetry: {enabled} (source: {})", status.source);
    println!(
        "Installation ID: {}",
        status.installation_id.as_deref().unwrap_or("not created")
    );
    println!("Registration recorded: {}", status.registration_recorded);
    println!(
        "Current release recorded: {}",
        status.current_release_recorded
    );
}

pub fn run_reset_id() {
    if let Err(error) = store::reset_id() {
        eprintln!("cua-driver: failed to reset telemetry ID: {error}");
        crate::cli::exit(1);
    }
    println!("Telemetry installation ID and event markers erased. The enable/disable preference was retained.");
}

pub fn run_inspect(event: &str) {
    match inspect_event(event) {
        Ok(payload) => println!("{payload:#}"),
        Err(error) => {
            eprintln!("cua-driver: {error}");
            crate::cli::exit(64);
        }
    }
}

/// One representative payload per event, built exactly as a real one is.
pub fn inspect_event(event_name: &str) -> Result<Value, String> {
    let (transport, properties) = match event_name {
        event::INSTALLATION_REGISTERED | event::RELEASE_INSTALLED => {
            (Transport::Cli, lifecycle::lifecycle_properties())
        }
        event::DAILY_SUMMARY => {
            let one = |key: &str| [(key.to_owned(), 1)].into();
            let sample = RollupCounts {
                cli_commands_total: 1,
                cli_commands: one("other"),
                tool_calls_total: 1,
                tool_calls: one("other"),
                computer_actions_total: 1,
                transports: one("cli"),
                modalities: one("window"),
                sessions_started: 1,
                sessions_ended: 1,
                sessions_explicit: 1,
                ..RollupCounts::default()
            };
            let properties = sample.summary_properties(rollup::DAILY_ROLLUP_INTERVAL_SECS);
            (Transport::Cli, properties)
        }
        event::SERVE_START_LEGACY => (Transport::Daemon, json!({})),
        event::CLI_COMPLETED => (
            Transport::Cli,
            json!({
                "command": "other",
                "tool_name": "not_applicable",
                "operation": "not_applicable",
                "computer_action": false,
                "client_kind": "not_applicable",
                "success": true,
                "exit_class": "success",
                "duration_bucket": "lt_100ms",
            }),
        ),
        event::MCP_SESSION_STARTED => (
            Transport::McpStdio,
            json!({
                "mcp_client": "unknown",
                "mcp_client_version_major": "unknown",
                "protocol_version": "unknown",
                "capability_tools": false,
                "capability_roots": false,
                "capability_sampling": false,
                "capability_experimental": false,
                "capability_elicitation_form": false,
                "capability_elicitation_url": false,
                "reported_provider": "unknown",
                "reported_model": "unknown",
                "reported_agent": "unknown",
                "reported_agent_version_major": "unknown",
                "execution_mode": execution_mode(),
            }),
        ),
        event::MCP_TOOL_COMPLETED => (
            Transport::McpStdio,
            json!({
                "tool_name": "other",
                "operation": "not_applicable",
                "computer_action": false,
                "success": true,
                "error_class": "none",
                "refusal_code": "none",
                "duration_bucket": "lt_10ms",
                "output_type": "empty",
                "output_size_bucket": "0",
                "execution_mode": execution_mode(),
            }),
        ),
        event::MCP_STARTUP_COMPLETED => (
            Transport::McpStdio,
            json!({
                "path": "daemon_proxy",
                "daemon": "already_running",
                "success": true,
                "reason": "none",
                "duration_bucket": "lt_100ms",
                "execution_mode": execution_mode(),
            }),
        ),
        event::AGENT_SESSION_STARTED => (
            Transport::McpStdio,
            json!({
                "declaration": "start_session",
                "revived": false,
                "concurrent_sessions_bucket": "1",
                "entry_transport": "mcp_stdio",
                "client_kind": "mcp",
                "execution_mode": execution_mode(),
            }),
        ),
        event::AGENT_SESSION_ENDED => (
            Transport::McpStdio,
            json!({
                "end_reason": "explicit",
                "duration_bucket": "lt_10s",
                "tool_count_bucket": "1_4",
                "computer_action_count_bucket": "1_4",
                "error_count_bucket": "0",
                "browser_refusal_count_bucket": "0",
                "had_successful_tool": true,
                "had_successful_computer_action": true,
                "used_browser": true,
                "used_cursor_tools": false,
                "used_recording": false,
                "used_config_write": false,
                "cursor_outcome_observed": true,
                "cursor_overlay_enabled_at_end": true,
                "multi_cursor_bucket": "1",
                "observed_multiple_transports": false,
                "client_kind": "mcp",
                "execution_mode": execution_mode(),
            }),
        ),
        event::PERMISSIONS_GATE_STARTED => (
            Transport::Daemon,
            json!({
                "missing_accessibility": true,
                "missing_screen_recording": true,
            }),
        ),
        event::PERMISSIONS_GATE_DISMISSED => (
            Transport::Daemon,
            json!({
                "missing_accessibility": true,
                "missing_screen_recording": true,
                "duration_bucket": "2s_9_999ms",
            }),
        ),
        event::PERMISSIONS_GATE_COMPLETED => (
            Transport::Daemon,
            json!({
                "missing_accessibility": true,
                "missing_screen_recording": true,
                "panel_shown": true,
                "dismissed": false,
                "resolution": "granted",
                "duration_bucket": "2s_9_999ms",
            }),
        ),
        event::UPDATE_CHECKED => (
            Transport::Cli,
            json!({
                "source": "cli",
                "outcome": "available",
                "target_version": "1.2.3",
                "cache_hit": false,
            }),
        ),
        event::UPDATE_APPLY_STARTED => (
            Transport::Cli,
            json!({"target_version": "1.2.3", "daemon_was_running": false}),
        ),
        event::UPDATE_APPLY_COMPLETED => (
            Transport::Cli,
            json!({
                "target_version": "1.2.3",
                "outcome": UpdateApplyOutcome::Installed,
                "failure_class": UpdateFailureClass::None,
                "daemon_was_running": false,
                "duration_bucket": "2s_9_999ms",
            }),
        ),
        _ => {
            return Err(format!(
                "unknown telemetry event; expected one of: {}",
                INSPECTABLE_EVENTS.join(", ")
            ));
        }
    };
    let identity = InstallationIdentity {
        id: "redacted-installation-id".to_owned(),
        persisted: read_install_id().is_some(),
    };
    Ok(build_payload(event_name, &properties, &identity, transport))
}

// ── Captures ─────────────────────────────────────────────────────────────

/// Record daemon startup in the local daily rollup.
pub fn capture_serve_start() {
    record_rollup(Transport::Daemon, |counts| {
        bump(&mut counts.serve_starts);
        count_transport(counts, Transport::Daemon);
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

fn count_transport(counts: &mut RollupCounts, transport: Transport) {
    increment_bounded_map(&mut counts.transports, transport.as_str(), 1);
}

struct TelemetryObserver;

impl cua_driver_core::server::StdioObserver for TelemetryObserver {
    fn on_session_started(&self, metadata: cua_driver_core::protocol::InitializeMetadata) {
        capture_mcp_session_started(metadata, Transport::McpStdio);
    }

    fn on_tool_completed(&self, outcome: ToolCompletionObservation) {
        capture_tool_completed(outcome, Transport::McpStdio);
    }
}

const MAX_TRACKED_AGENT_SESSIONS: usize = 256;
static AGENT_SESSIONS: LazyLock<Mutex<HashMap<String, AgentSession>>> =
    LazyLock::new(Mutex::default);

/// What one live agent session has used so far, by fixed category only.
struct AgentSession {
    entry_transport: Transport,
    modalities: BTreeSet<&'static str>,
}

fn tool_modality(tool_name: &str) -> Option<&'static str> {
    Some(match tool_name {
        "get_browser_state" | "browser_prepare" | "browser_cdp" => "browser",
        "set_agent_cursor" | "get_agent_cursor_state" => "cursor",
        "start_recording" | "stop_recording" => "recording",
        "set_config" => "config_write",
        _ => return None,
    })
}

impl cua_driver_core::session::SessionObserver for TelemetryObserver {
    fn on_session_started(&self, session_id: &str, observation: SessionStartObservation) {
        let mut sessions = AGENT_SESSIONS.lock().unwrap();
        if !is_enabled() {
            sessions.remove(session_id);
            return;
        }
        if sessions.contains_key(session_id) || sessions.len() >= MAX_TRACKED_AGENT_SESSIONS {
            return;
        }
        let transport = observation.transport.into();
        let session = AgentSession {
            entry_transport: transport,
            modalities: BTreeSet::new(),
        };
        sessions.insert(session_id.to_owned(), session);
        drop(sessions);
        record_rollup(transport, |counts| {
            bump(&mut counts.sessions_started);
            bump(match observation.declaration {
                SessionDeclaration::StartSession => &mut counts.sessions_explicit,
                _ => &mut counts.sessions_implicit,
            });
            count_transport(counts, transport);
        });
    }

    fn on_tool_completed(
        &self,
        session_id: &str,
        _transport: SessionTransport,
        _computer_action: bool,
        capture_modality: Option<CaptureModality>,
        outcome: &ToolCompletionObservation,
    ) {
        let mut sessions = AGENT_SESSIONS.lock().unwrap();
        if !is_enabled() {
            sessions.remove(session_id);
        } else if let Some(session) = sessions.get_mut(session_id) {
            let captured = capture_modality.map(|modality| match modality {
                CaptureModality::Window => "window",
                CaptureModality::Desktop => "desktop",
            });
            session.modalities.extend(captured);
            session.modalities.extend(tool_modality(&outcome.tool_name));
        }
    }

    fn on_session_ended(
        &self,
        session_id: &str,
        _reason: SessionEndReason,
        _cursor: Option<CursorOutcomeObservation>,
    ) {
        let session = AGENT_SESSIONS.lock().unwrap().remove(session_id);
        let Some(session) = session.filter(|_| is_enabled()) else {
            return;
        };
        record_rollup(session.entry_transport, |counts| {
            bump(&mut counts.sessions_ended);
            for modality in session.modalities {
                increment_bounded_map(&mut counts.modalities, modality, 1);
            }
        });
    }
}

static MCP_SESSION_OBSERVED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

pub(crate) fn capture_mcp_session_started(
    metadata: cua_driver_core::protocol::InitializeMetadata,
    transport: Transport,
) {
    if !is_enabled() {
        return;
    }
    let mcp_client = normalize_client(metadata.client_name.as_deref());
    let observation_key = match transport {
        Transport::McpHttp => format!("mcp_http:{mcp_client}"),
        _ => transport.as_str().to_owned(),
    };
    if !MCP_SESSION_OBSERVED.lock().unwrap().insert(observation_key) {
        return;
    }
    record_rollup(transport, |counts| {
        bump(&mut counts.mcp_sessions_started);
        increment_bounded_map(&mut counts.mcp_clients, mcp_client, 1);
        count_transport(counts, transport);
    });
}

pub(crate) fn capture_tool_completed(outcome: ToolCompletionObservation, transport: Transport) {
    let tool_name = match outcome.error_class {
        ToolErrorClass::UnknownTool | ToolErrorClass::InvalidParams => "other",
        _ => fixed_tool_name(&outcome.tool_name),
    };
    record_rollup(transport, |counts| {
        bump(&mut counts.tool_calls_total);
        if !outcome.success {
            bump(&mut counts.tool_errors_total);
        }
        if outcome.computer_action && !outcome.refusal_code.is_refusal() {
            bump(&mut counts.computer_actions_total);
        }
        increment_bounded_map(&mut counts.tool_calls, tool_name, 1);
        count_transport(counts, transport);
    });
}

pub(crate) fn capture_mcp_startup_completed(success: bool) {
    record_rollup(Transport::McpStdio, |counts| {
        bump(&mut counts.mcp_startups_total);
        if !success {
            bump(&mut counts.mcp_startup_errors);
        }
    });
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn capture_permissions_gate_started(
    missing_accessibility: bool,
    missing_screen_recording: bool,
) {
    capture_bounded(
        event::PERMISSIONS_GATE_STARTED,
        json!({
            "missing_accessibility": missing_accessibility,
            "missing_screen_recording": missing_screen_recording,
        }),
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
        json!({
            "missing_accessibility": missing_accessibility,
            "missing_screen_recording": missing_screen_recording,
            "duration_bucket": duration_bucket(elapsed),
        }),
        Transport::Daemon,
    );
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
    capture_bounded(
        event::PERMISSIONS_GATE_COMPLETED,
        json!({
            "missing_accessibility": missing_accessibility,
            "missing_screen_recording": missing_screen_recording,
            "panel_shown": panel_shown,
            "dismissed": dismissed,
            "resolution": resolution,
            "duration_bucket": duration_bucket(elapsed),
        }),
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

/// Record an update check in the local daily rollup without spawning a worker
/// process or issuing a per-check HTTP request.
pub(crate) fn capture_update_checked(outcome: UpdateCheckOutcome) {
    record_rollup(Transport::Cli, |counts| {
        bump(&mut counts.update_checks_total);
        match outcome {
            UpdateCheckOutcome::Available => bump(&mut counts.update_checks_available),
            UpdateCheckOutcome::Unavailable => bump(&mut counts.update_checks_unavailable),
            UpdateCheckOutcome::UpToDate => {}
        }
    });
}

fn target_version(version: Option<&str>) -> String {
    version
        .and_then(strict_release_version)
        .unwrap_or_else(|| "unknown".to_owned())
}

pub(crate) fn capture_update_apply_started(version: &str, daemon_was_running: bool) {
    capture_bounded(
        event::UPDATE_APPLY_STARTED,
        json!({
            "target_version": target_version(Some(version)),
            "daemon_was_running": daemon_was_running,
        }),
        Transport::Cli,
    );
}

pub(crate) fn capture_update_apply_completed(
    version: Option<&str>,
    outcome: UpdateApplyOutcome,
    failure_class: UpdateFailureClass,
    daemon_was_running: bool,
    elapsed: Duration,
) {
    capture_bounded(
        event::UPDATE_APPLY_COMPLETED,
        json!({
            "target_version": target_version(version),
            "outcome": outcome,
            "failure_class": failure_class,
            "daemon_was_running": daemon_was_running,
            "duration_bucket": duration_bucket(elapsed),
        }),
        Transport::Cli,
    );
}

/// Record a finite CLI command in the local daily rollup without spawning a
/// detached child process or issuing a per-call HTTP request.
pub(crate) fn record_cli_completed(command: &str, exit_code: i32) {
    record_rollup(Transport::Cli, |counts| {
        bump(&mut counts.cli_commands_total);
        if exit_code != 0 {
            bump(&mut counts.cli_errors_total);
        }
        increment_bounded_map(&mut counts.cli_commands, fixed_cli_command(command), 1);
        count_transport(counts, Transport::Cli);
    });
}

/// Whether an older binary spawned this process as one of its telemetry
/// workers during an in-flight upgrade. Such a worker has nothing left to do
/// and must exit instead of entering MCP mode.
pub(crate) fn is_legacy_worker() -> bool {
    [ENV_CLI_COMPLETION_WORKER, ENV_UPDATE_EVENT_WORKER]
        .into_iter()
        .any(|name| parse_env_bool(name).unwrap_or(false))
}

// An older launcher can still own this invocation's completion.
pub(crate) fn is_wrapped_cli_child() -> bool {
    parse_env_bool(ENV_CLI_WRAPPED_CHILD).unwrap_or(false)
}

// ── Closed vocabularies ──────────────────────────────────────────────────

const CLI_COMMANDS: &[&str] = &[
    "list_tools",
    "describe",
    "mcp_config",
    "manifest",
    "call",
    "stop",
    "status",
    "recording",
    "dump_docs",
    "update",
    "check_update",
    "doctor",
    "diagnose",
    "permissions",
    "autostart",
    "kwin_capture",
    "skills",
    "perception",
    "config",
];

fn fixed_cli_command(command: &str) -> &'static str {
    CLI_COMMANDS
        .iter()
        .find(|known| **known == command)
        .copied()
        .unwrap_or("other")
}

/// Arbitrary argv passes only when it matches a canonical tool exactly:
/// cua-driver-core tests assert that each has a capability entry.
fn fixed_tool_name(tool_name: &str) -> &str {
    if cua_driver_core::tool::default_capabilities_for(tool_name).is_empty() {
        "other"
    } else {
        tool_name
    }
}

fn normalize_client(value: Option<&str>) -> &'static str {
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
            return canonical;
        }
    }
    if normalized == "pi" || normalized.starts_with("pi/") || normalized.starts_with("pi ") {
        return "pi";
    }
    if normalized.is_empty() {
        "unknown"
    } else {
        "other"
    }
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

// ── Delivery ─────────────────────────────────────────────────────────────

fn record_rollup(transport: Transport, mutate: impl FnOnce(&mut RollupCounts)) {
    if !is_enabled() {
        return;
    }
    let (Some(home), Some(identity)) = (telemetry_home_dir(), get_or_create_install_id()) else {
        return;
    };
    let now = current_epoch_secs();
    let Some((pending, payload)) = claim_summary(&home, &identity, transport, now, mutate) else {
        return;
    };
    dispatch_background_task(move || {
        if post_success(&mut post_to_posthog, &payload, event::DAILY_SUMMARY) {
            commit_rollup_flush(&home, &pending, now);
        }
    });
}

/// Count one event, and claim the daily summary when it is due.
fn claim_summary(
    home: &std::path::Path,
    identity: &InstallationIdentity,
    transport: Transport,
    now: u64,
    mutate: impl FnOnce(&mut RollupCounts),
) -> Option<(PendingRollupFlush, Value)> {
    if !is_enabled() || !identity.persisted {
        return None;
    }
    let pending = update_rollup_and_claim_flush(home, now, mutate)?;
    let properties = pending
        .counts
        .summary_properties(pending.window_duration_secs);
    let payload = build_payload(event::DAILY_SUMMARY, &properties, identity, transport);
    Some((pending, payload))
}

fn capture_bounded(event_name: &'static str, properties: Value, transport: Transport) {
    if !is_enabled() {
        return;
    }
    let (Some(home), Some(identity)) = (telemetry_home_dir(), get_or_create_install_id()) else {
        return;
    };
    capture_bounded_with(
        &home,
        &identity,
        event_name,
        properties,
        transport,
        current_epoch_secs(),
        |event_name, payload| {
            dispatch_background_task(move || {
                if let Err(error) = post_to_posthog(&payload) {
                    debug_log(format_args!("{event_name} failed: {error}"));
                }
            });
        },
    );
}

fn capture_bounded_with(
    home: &std::path::Path,
    identity: &InstallationIdentity,
    event_name: &'static str,
    properties: Value,
    transport: Transport,
    now: u64,
    emit: impl FnOnce(&'static str, Value),
) -> bool {
    if !is_enabled() || !identity.persisted || !reserve_daily_budget(home, now) {
        return false;
    }
    emit(
        event_name,
        build_payload(event_name, &properties, identity, transport),
    );
    true
}

fn build_payload(
    event_name: &str,
    properties: &Value,
    identity: &InstallationIdentity,
    transport: Transport,
) -> Value {
    let version = current_product_version();
    let common = json!({
        "telemetry_schema_version": 3,
        "os_family": os_family(),
        "os_major": os_major(),
        "arch": arch(),
        "is_ci": is_ci(),
        "is_synthetic": parse_env_bool(ENV_TELEMETRY_SYNTHETIC).unwrap_or(false),
        "transport": transport.as_str(),
        "process_session_id": process_session_id(),
        "id_persisted": identity.persisted,
        "$process_person_profile": false,
        // No location lookup from the request IP (same as Lume and the cua SDK).
        "$geoip_disable": true,
        "$lib": "cua-driver-rs",
        "$lib_version": version,
    });
    // An event may name its own product version; every other common property wins.
    let mut merged = Map::from_iter([("product_version".to_owned(), json!(version))]);
    for source in [properties, &common] {
        merged.extend(source.as_object().cloned().unwrap_or_default());
    }
    json!({
        "api_key": POSTHOG_API_KEY,
        "event": event_name,
        "distinct_id": identity.id,
        "properties": merged,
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

fn post_success(
    post: &mut impl FnMut(&Value) -> Result<u16, String>,
    payload: &Value,
    event_name: &str,
) -> bool {
    match post(payload) {
        Ok(200..=299) => return true,
        Ok(status) => debug_log(format_args!(
            "{event_name} returned {status}; marker not written"
        )),
        Err(error) => debug_log(format_args!(
            "{event_name} failed: {error}; marker not written"
        )),
    }
    false
}

fn post_to_posthog(payload: &Value) -> Result<u16, String> {
    // Unit tests drive the real capture paths; none of them may reach the
    // network, whatever the developer's or runner's opt-out variables say.
    if cfg!(test) {
        return Err("telemetry delivery is disabled in unit tests".to_owned());
    }
    ureq::Agent::config_builder()
        .timeout_global(Some(POSTHOG_TIMEOUT))
        .build()
        .new_agent()
        .post(POSTHOG_CAPTURE_URL)
        .header("Content-Type", "application/json")
        .send_json(payload)
        .map(|response| response.status().as_u16())
        .map_err(|error| error.to_string())
}

// ── Environment ──────────────────────────────────────────────────────────

fn current_product_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

fn current_epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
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

fn debug_log(args: std::fmt::Arguments<'_>) {
    if parse_env_bool(ENV_TELEMETRY_DEBUG).unwrap_or(false) {
        eprintln!("[telemetry] {args}");
    } else {
        tracing::debug!(target: "cua_driver::telemetry", "{args}");
    }
}

fn os_family() -> &'static str {
    match std::env::consts::OS {
        os @ ("macos" | "windows" | "linux") => os,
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
        arch @ ("x86_64" | "x86") => arch,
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

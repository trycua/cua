// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Content-free product telemetry.
//!
//! On by default outside CI. The first of these that is set decides:
//! `DO_NOT_TRACK`, `CUA_DRIVER_RS_TELEMETRY_ENABLED`, `CUA_TELEMETRY_ENABLED`,
//! `CUA_TELEMETRY`, an opt-out saved by any Cua program or by
//! `cua-driver telemetry disable`, CI, then the saved opt-in.
//!
//! Almost everything is counted in a local file and sent as one
//! `cua_driver_daily_summary` per 24 hours. These events are sent on their own:
//! `cua_driver_installation_registered` and `cua_driver_release_installed`,
//! once each per installation and release; `cua_driver_permissions_gate_*`
//! while macOS permissions are being granted; and `cua_driver_update_apply_*`
//! around `cua-driver update --apply`. An installation sends at most
//! [`DAILY_EVENTS`] events in 24 hours, of every kind together.
//!
//! Counters and properties take only fixed names: never prompts, tool
//! arguments or results, typed text, screenshots, app or window names, URLs,
//! paths or raw errors.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cua_driver_core::protocol::InitializeMetadata;
use cua_driver_core::server::{ToolCompletionObservation, ToolErrorClass};
use cua_driver_core::session::SessionTransport as Transport;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::env_vars;

const CAPTURE_URL: &str = "https://eu.i.posthog.com/capture/";
const API_KEY: &str = "phc_eSkLnbLxsnYFaXksif1ksbrNzYlJShr35miFLDppF14";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const DAY: u64 = 24 * 60 * 60;
const RETRY_AFTER: u64 = 3 * 60 * 60;
const DAILY_EVENTS: u64 = 10;
const MAX_SESSIONS: usize = 256;
const NOTICE: &str = "Cua Driver sends content-free product telemetry by default. Run `cua-driver telemetry disable` to stop it; `cua-driver telemetry status` shows the current setting.";

// Files in the telemetry home. The names are shared with the installers.
const CONFIG: &str = "config.json";
const INSTALL_ID: &str = ".telemetry_id";
const INSTALL_CHANNEL: &str = ".telemetry_install_channel";
const REGISTERED: &str = ".installation_recorded";
const RELEASES: &str = ".release_installed";
const STATE: &str = "telemetry_rollup.json";
const STATE_LOCK: &str = ".telemetry_rollup.lock";

// ── Setting ──────────────────────────────────────────────────────────────

/// Whether telemetry is on, and what decided it.
fn setting() -> (bool, &'static str) {
    // A host app answers for what its users send, so its driver sends nothing
    // and no setting here turns that on.
    if host_owned() {
        return (false, "embedded");
    }
    if env_vars::var("DO_NOT_TRACK").is_some_and(|value| {
        let value = value.trim();
        !value.is_empty() && value != "0" && !value.eq_ignore_ascii_case("false")
    }) {
        return (false, "do_not_track");
    }
    for (name, source) in [
        ("CUA_DRIVER_RS_TELEMETRY_ENABLED", "environment"),
        ("CUA_TELEMETRY_ENABLED", "environment_compat"),
        (cua_telemetry::config::ENV_TELEMETRY, "environment_shared"),
    ] {
        if let Some(enabled) = env_vars::flag(name) {
            return (enabled, source);
        }
    }
    // A unit test must not read the developer's own `~/.cua`.
    let shared_home = match env_vars::var_os("CUA_HOME") {
        Some(home) => Some(PathBuf::from(home)),
        None if cfg!(test) => None,
        None => cua_telemetry::config::cua_home(&cua_telemetry::config::process_env),
    };
    if shared_home.and_then(|home| cua_telemetry::config::config_value(&home)) == Some(false) {
        return (false, "shared_config");
    }
    match home().and_then(|home| saved_setting(&home)) {
        Some((false, source)) => (false, source),
        _ if cua_telemetry::config::is_ci(&env_vars::var) => (false, "ci"),
        Some(saved) => saved,
        None => (true, "default"),
    }
}

fn host_owned() -> bool {
    let embedded = env_vars::var_os(cua_driver_core::EMBEDDED_ENV);
    cua_driver_core::is_embedded_sentinel(embedded.as_deref())
        || (cfg!(not(test)) && cua_driver_core::host_owned_runtime())
}

fn home() -> Option<PathBuf> {
    crate::bundle::app_paths().telemetry_dir
}

/// The choice saved in the driver's config file, if there is one.
///
/// The file may hold an opt-out, so doubt means off, as in the shared config:
/// one that exists but cannot be read or parsed, or a value that is neither on
/// nor off, never turns telemetry back on.
fn saved_setting(home: &Path) -> Option<(bool, &'static str)> {
    const INVALID: (bool, &str) = (false, "invalid_config");
    let text = match std::fs::read_to_string(home.join(CONFIG)) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return Some(INVALID),
    };
    // `config_file::update_at` also takes a blank file for an empty object.
    if text.trim().is_empty() {
        return None;
    }
    let Ok(config) = serde_json::from_str::<serde_json::Map<String, Value>>(&text) else {
        return Some(INVALID);
    };
    let enabled = match config.get("telemetry_enabled")? {
        Value::Bool(enabled) => Some(*enabled),
        Value::String(word) => cua_telemetry::config::parse_bool(word),
        _ => None,
    };
    Some(enabled.map_or(INVALID, |enabled| (enabled, "persisted")))
}

// ── `cua-driver telemetry` ───────────────────────────────────────────────

pub fn run_set_enabled(enabled: bool) {
    let saved = home()
        .ok_or_else(|| "$HOME is not set".to_owned())
        .and_then(|home| {
            cua_driver_core::config_file::update_at(&home.join(CONFIG), |config| {
                config.insert("telemetry_enabled".into(), enabled.into());
            })
        });
    if let Err(error) = saved {
        eprintln!("cua-driver: failed to save the telemetry setting: {error}");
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

#[derive(Serialize)]
pub struct Status {
    pub enabled: bool,
    pub source: &'static str,
    /// The first eight characters.
    pub installation_id: Option<String>,
}

pub fn status() -> Status {
    let (enabled, source) = setting();
    Status {
        enabled,
        source,
        installation_id: home()
            .and_then(|home| read_install_id(&home))
            .map(|id| format!("{}…", &id[..8])),
    }
}

pub fn run_status(json: bool) {
    let status = status();
    if json {
        println!("{:#}", json!(status));
        return;
    }
    let word = if status.enabled {
        "enabled"
    } else {
        "disabled"
    };
    println!("Telemetry: {word} (source: {})", status.source);
    let id = status.installation_id.as_deref().unwrap_or("not created");
    println!("Installation ID: {id}");
}

pub fn run_reset_id() {
    if let Err(error) = reset(home()) {
        eprintln!("cua-driver: failed to reset telemetry ID: {error}");
        crate::cli::exit(1);
    }
    println!("Telemetry installation ID and event markers erased. The enable/disable preference was retained.");
}

fn reset(home: Option<PathBuf>) -> std::io::Result<()> {
    let Some(home) = home.filter(|home| home.is_dir()) else {
        return Ok(());
    };
    let _lock = lock(&home)?;
    for name in [INSTALL_ID, REGISTERED, INSTALL_CHANNEL, STATE] {
        absent_is_ok(std::fs::remove_file(home.join(name)))?;
    }
    absent_is_ok(std::fs::remove_dir_all(home.join(RELEASES)))
}

fn absent_is_ok(result: std::io::Result<()>) -> std::io::Result<()> {
    result.or_else(|error| match error.kind() {
        std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(error),
    })
}

// ── Local state ──────────────────────────────────────────────────────────

/// Totals by fixed name, either one of [`TOTALS`] or `group.name` with a group
/// from [`GROUPS`].
type Counts = BTreeMap<String, u64>;

const TOTALS: [&str; 16] = [
    "cli_commands_total",
    "cli_errors_total",
    "tool_calls_total",
    "tool_errors_total",
    "computer_actions_total",
    "sessions_started",
    "sessions_ended",
    "sessions_explicit",
    "sessions_implicit",
    "mcp_sessions_started",
    "mcp_startups_total",
    "mcp_startup_errors",
    "serve_starts",
    "update_checks_total",
    "update_checks_available",
    "update_checks_unavailable",
];
const GROUPS: [&str; 5] = [
    "cli_commands",
    "tool_calls",
    "transports",
    "modalities",
    "mcp_clients",
];

fn add(counts: &mut Counts, name: impl Into<String>) {
    *counts.entry(name.into()).or_default() += 1;
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    /// When the current counts began.
    since: Option<u64>,
    last_attempt: Option<u64>,
    /// When the current budget of [`DAILY_EVENTS`] began, and its use.
    budget_since: Option<u64>,
    budget_used: u64,
    counts: Counts,
}

/// Counts being delivered. They stay in the state until that succeeds, so a
/// process that exits in between loses nothing.
#[derive(Debug, PartialEq)]
struct Pending {
    counts: Counts,
    attempt: u64,
    window: u64,
}

/// Whether `period` seconds passed since `since`. A clock that moved back
/// counts as passed, so it cannot hold anything up.
fn passed(since: u64, now: u64, period: u64) -> bool {
    now.checked_sub(since).is_none_or(|age| age >= period)
}

impl State {
    /// Reserve the next delivery attempt, so that failures and several
    /// processes together stay within one attempt per [`RETRY_AFTER`].
    fn take_attempt(&mut self, now: u64) -> bool {
        let due = self
            .last_attempt
            .is_none_or(|last| passed(last, now, RETRY_AFTER));
        if due {
            self.last_attempt = Some(now);
        }
        due
    }

    /// Use one event of the daily budget, if any is left.
    fn take_budget(&mut self, now: u64) -> bool {
        if self
            .budget_since
            .is_none_or(|since| passed(since, now, DAY))
        {
            self.budget_since = Some(now);
            self.budget_used = 0;
        }
        let left = self.budget_used < DAILY_EVENTS;
        self.budget_used += u64::from(left);
        left
    }

    /// The counts of a finished day, when a summary is due.
    fn take_summary(&mut self, now: u64) -> Option<Pending> {
        let since = *self.since.get_or_insert(now);
        if !passed(since, now, DAY) || !self.take_attempt(now) || !self.take_budget(now) {
            return None;
        }
        Some(Pending {
            counts: self.counts.clone(),
            attempt: now,
            window: now.saturating_sub(since),
        })
    }

    /// Remove delivered counts. A reset or a later attempt voids `sent`.
    fn delivered(&mut self, sent: &Pending) {
        if self.last_attempt != Some(sent.attempt) {
            return;
        }
        self.counts.retain(|name, count| {
            *count = count.saturating_sub(sent.counts.get(name).copied().unwrap_or(0));
            *count > 0
        });
        self.since = (!self.counts.is_empty()).then_some(sent.attempt);
    }
}

/// The summary's properties. Every one is present, so a zero is not a gap.
fn summary(counts: &Counts, window: u64) -> Value {
    let mut properties = json!({
        "window_duration_secs": window,
        "execution_mode": execution_mode(),
    });
    for total in TOTALS {
        properties[total] = counts.get(total).copied().unwrap_or(0).into();
    }
    for group in GROUPS {
        properties[group] = json!({});
    }
    for (name, count) in counts {
        if let Some((group, name)) = name.split_once('.').filter(|(g, _)| GROUPS.contains(g)) {
            properties[group][name] = json!(count);
        }
    }
    properties
}

/// Lock the state without holding up the caller for long.
fn lock(home: &Path) -> std::io::Result<File> {
    std::fs::create_dir_all(home)?;
    let file = File::create(home.join(STATE_LOCK))?;
    for _ in 0..25 {
        if file.try_lock().is_ok() {
            return Ok(file);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    Err(std::io::ErrorKind::WouldBlock.into())
}

/// Edit the state under its lock. `None` when the state is unavailable.
fn edit_state<T>(home: &Path, edit: impl FnOnce(&mut State) -> T) -> Option<T> {
    let run = || -> std::io::Result<T> {
        let _lock = lock(home)?;
        let path = home.join(STATE);
        let saved = std::fs::read(&path).ok();
        let mut state = saved
            .and_then(|json| serde_json::from_slice(&json).ok())
            .unwrap_or_default();
        let result = edit(&mut state);
        write_atomic(&path, &serde_json::to_vec(&state)?)?;
        Ok(result)
    };
    run().map_err(|error| debug(&error)).ok()
}

/// Replace `path` as a private file. A link in its place is replaced, never
/// followed.
fn write_atomic(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
    let temporary = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut write = || {
        let mut file = options.write(true).create_new(true).open(&temporary)?;
        file.write_all(contents)?;
        drop(file);
        std::fs::rename(&temporary, path)
    };
    write().inspect_err(|_| {
        let _ = std::fs::remove_file(&temporary);
    })
}

fn read_install_id(home: &Path) -> Option<String> {
    let id = std::fs::read_to_string(home.join(INSTALL_ID)).ok()?;
    let id = id.trim();
    uuid::Uuid::parse_str(id).is_ok().then(|| id.to_owned())
}

/// The saved installation ID, creating it once. Nothing is sent without one.
fn install_id(home: &Path) -> Option<String> {
    edit_state(home, |_| {
        read_install_id(home).or_else(|| {
            let id = uuid::Uuid::new_v4().to_string();
            write_atomic(&home.join(INSTALL_ID), id.as_bytes()).ok()?;
            Some(id)
        })
    })?
}

// ── Captures ─────────────────────────────────────────────────────────────

/// Count one use of each name, and send the daily summary when it is due.
fn record(transport: Transport, names: &[&str]) {
    if !setting().0 {
        return;
    }
    let Some(home) = home() else { return };
    let now = unix_now();
    let due = edit_state(&home, |state| {
        for name in names {
            add(&mut state.counts, *name);
        }
        state.take_summary(now)
    });
    if let Some(pending) = due.flatten() {
        in_background(move || {
            let properties = summary(&pending.counts, pending.window);
            if send(&home, DAILY_SUMMARY, transport, properties, &mut post) {
                edit_state(&home, |state| state.delivered(&pending));
            }
        });
    }
}

/// [`record`] something that `transport` itself carried.
fn record_use(transport: Transport, names: &[&str]) {
    let used = format!("transports.{}", transport.as_str());
    record(transport, &[names, &[&used]].concat());
}

/// Send one event on its own, within the daily budget.
fn capture(event: &'static str, transport: Transport, properties: Value) {
    if setting().0 {
        in_background(move || deliver(event, transport, properties, &mut post));
    }
}

fn deliver(event: &str, transport: Transport, properties: Value, post: Post) {
    let Some(home) = home().filter(|_| setting().0) else {
        return;
    };
    if edit_state(&home, |state| state.take_budget(unix_now())) == Some(true) {
        send(&home, event, transport, properties, post);
    }
}

pub fn record_cli_completed(command: &str, exit_code: i32) {
    let command = format!("cli_commands.{command}");
    let names = ["cli_commands_total", &command, "cli_errors_total"];
    record_use(Transport::Cli, &names[..2 + usize::from(exit_code != 0)]);
}

pub fn capture_serve_start() {
    record_use(Transport::Daemon, &["serve_starts"]);
}

pub fn capture_mcp_startup(ready: bool) {
    let names = ["mcp_startups_total", "mcp_startup_errors"];
    record(Transport::McpStdio, &names[..1 + usize::from(!ready)]);
}

/// Count an update check: whether a newer release exists, or `None` when no
/// answer was available.
pub fn capture_update_check(newer: Option<bool>) {
    let names: &[_] = match newer {
        Some(true) => &["update_checks_total", "update_checks_available"],
        Some(false) => &["update_checks_total"],
        None => &["update_checks_total", "update_checks_unavailable"],
    };
    record(Transport::Cli, names);
}

pub fn capture_update_state(state: &crate::version_check::UpdateState) {
    let answered = state.latest_version.is_some();
    capture_update_check(answered.then_some(state.update_available));
}

pub fn capture_update_started(version: &str, daemon_was_running: bool) {
    let properties = update_started(Some(version), daemon_was_running);
    capture(UPDATE_STARTED, Transport::Cli, properties);
}

/// `outcome` is installed, already_current or failed; `failure` is none,
/// check_failed, installer_exit or installer_launch.
pub fn capture_update_applied(
    version: Option<&str>,
    outcome: &'static str,
    failure: &'static str,
    daemon_was_running: bool,
    elapsed: Duration,
) {
    let mut properties = update_started(version, daemon_was_running);
    properties["outcome"] = outcome.into();
    properties["failure_class"] = failure.into();
    properties["duration_bucket"] = duration_bucket(elapsed).into();
    capture(UPDATE_COMPLETED, Transport::Cli, properties);
}

fn update_started(version: Option<&str>, daemon_was_running: bool) -> Value {
    let version = version
        .map(|version| version.trim().trim_start_matches('v'))
        .filter(|version| cua_telemetry::schema::is_strict_version(version))
        .unwrap_or("unknown");
    json!({ "target_version": version, "daemon_was_running": daemon_was_running })
}

#[cfg(any(target_os = "macos", test))]
pub fn capture_gate_started(missing_accessibility: bool, missing_screen_recording: bool) {
    let properties = gate(missing_accessibility, missing_screen_recording);
    capture(GATE_STARTED, Transport::Daemon, properties);
}

#[cfg(any(target_os = "macos", test))]
pub fn capture_gate_dismissed(
    missing_accessibility: bool,
    missing_screen_recording: bool,
    elapsed: Duration,
) {
    let mut properties = gate(missing_accessibility, missing_screen_recording);
    properties["duration_bucket"] = duration_bucket(elapsed).into();
    capture(GATE_DISMISSED, Transport::Daemon, properties);
}

#[cfg(any(target_os = "macos", test))]
pub fn capture_gate_completed(
    missing_accessibility: bool,
    missing_screen_recording: bool,
    panel_shown: bool,
    dismissed: bool,
    granted: bool,
    elapsed: Duration,
) {
    let mut properties = gate(missing_accessibility, missing_screen_recording);
    properties["panel_shown"] = panel_shown.into();
    properties["dismissed"] = dismissed.into();
    properties["resolution"] = match (granted, dismissed) {
        (false, _) => "timeout",
        (true, true) => "dismissed_then_granted",
        (true, false) => "granted",
    }
    .into();
    properties["duration_bucket"] = duration_bucket(elapsed).into();
    capture(GATE_COMPLETED, Transport::Daemon, properties);
}

fn gate(missing_accessibility: bool, missing_screen_recording: bool) -> Value {
    json!({
        "missing_accessibility": missing_accessibility,
        "missing_screen_recording": missing_screen_recording,
    })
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

fn record_tool(outcome: &ToolCompletionObservation, transport: Transport) {
    // A name counts only when it is a canonical tool; anything else is input.
    let known = !matches!(
        outcome.error_class,
        ToolErrorClass::UnknownTool | ToolErrorClass::InvalidParams
    ) && !cua_driver_core::wire::default_capabilities_for(&outcome.tool_name)
        .is_empty();
    let tool = if known { &outcome.tool_name } else { "other" };
    let tool = format!("tool_calls.{tool}");
    let mut names = vec!["tool_calls_total", &tool];
    if !outcome.success {
        names.push("tool_errors_total");
    }
    if outcome.computer_action && !outcome.refusal_code.is_refusal() {
        names.push("computer_actions_total");
    }
    record_use(transport, &names);
}

/// Observe the MCP clients, sessions and tool calls this process serves.
pub fn register_observer() {
    let _ = cua_driver_core::server::set_server_observer(Arc::new(Observer::default()));
}

#[derive(Default)]
struct Observer {
    mcp_client_seen: AtomicBool,
    /// Live agent sessions by label, which is used for nothing else: the
    /// transport that began each, and the modalities it used.
    sessions: Mutex<HashMap<String, (Transport, BTreeSet<&'static str>)>>,
}

impl Observer {
    fn sessions(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<String, (Transport, BTreeSet<&'static str>)>> {
        self.sessions.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl cua_driver_core::server::ServerObserver for Observer {
    fn on_session_started(&self, metadata: InitializeMetadata) {
        if !self.mcp_client_seen.swap(true, Ordering::Relaxed) {
            let client = format!("mcp_clients.{}", client(metadata.client_name.as_deref()));
            record_use(Transport::McpStdio, &["mcp_sessions_started", &client]);
        }
    }

    fn on_tool_completed(&self, outcome: ToolCompletionObservation, transport: Transport) {
        record_tool(&outcome, transport);
    }

    fn on_agent_call(&self, session: &str, explicit: bool, transport: Transport) {
        let mut sessions = self.sessions();
        if sessions.contains_key(session) || sessions.len() >= MAX_SESSIONS || !setting().0 {
            return;
        }
        sessions.insert(session.to_owned(), (transport, BTreeSet::new()));
        drop(sessions);
        let kind = if explicit {
            "sessions_explicit"
        } else {
            "sessions_implicit"
        };
        record_use(transport, &["sessions_started", kind]);
    }

    fn on_agent_call_completed(&self, session: &str, modalities: &[&'static str]) {
        if let Some((_, used)) = self.sessions().get_mut(session) {
            used.extend(modalities);
        }
    }

    fn on_agent_session_ended(&self, session: &str) {
        let Some((transport, used)) = self.sessions().remove(session) else {
            return;
        };
        let used: Vec<_> = used
            .iter()
            .map(|modality| format!("modalities.{modality}"))
            .collect();
        let names: Vec<_> = std::iter::once("sessions_ended")
            .chain(used.iter().map(String::as_str))
            .collect();
        record(transport, &names);
    }
}

/// The self-reported MCP client name as one of a fixed set.
fn client(name: Option<&str>) -> &'static str {
    let name = name.unwrap_or_default().trim().to_ascii_lowercase();
    if name.is_empty() {
        return "unknown";
    }
    [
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
    ]
    .into_iter()
    .find(|(known, _)| name.contains(known))
    .map(|(_, label)| label)
    .or((name.split(['/', ' ']).next() == Some("pi")).then_some("pi"))
    .unwrap_or("other")
}

// ── `cua-driver telemetry inspect` ───────────────────────────────────────

const REGISTERED_EVENT: &str = "cua_driver_installation_registered";
const RELEASE_EVENT: &str = "cua_driver_release_installed";
const DAILY_SUMMARY: &str = "cua_driver_daily_summary";
const GATE_STARTED: &str = "cua_driver_permissions_gate_started";
const GATE_DISMISSED: &str = "cua_driver_permissions_gate_dismissed";
const GATE_COMPLETED: &str = "cua_driver_permissions_gate_completed";
const UPDATE_STARTED: &str = "cua_driver_update_apply_started";
const UPDATE_COMPLETED: &str = "cua_driver_update_apply_completed";

/// Every event name `inspect` knows. The ones without a constant above are
/// counted in the daily summary and never sent on their own.
pub const EVENTS: [&str; 16] = [
    REGISTERED_EVENT,
    RELEASE_EVENT,
    DAILY_SUMMARY,
    "cua_driver_serve",
    "cua_driver_cli_completed",
    "cua_driver_mcp_session_started",
    "cua_driver_mcp_tool_completed",
    "cua_driver_mcp_startup_completed",
    "cua_driver_agent_session_started",
    "cua_driver_agent_session_ended",
    GATE_STARTED,
    GATE_DISMISSED,
    GATE_COMPLETED,
    "cua_driver_update_checked",
    UPDATE_STARTED,
    UPDATE_COMPLETED,
];

/// A sample of one of [`EVENTS`], built locally.
pub fn inspect(event: &str) -> Value {
    let mut transport = Transport::Cli;
    let mut in_mode = |other: Transport, mut properties: Value| {
        transport = other;
        properties["execution_mode"] = execution_mode().into();
        properties
    };
    let properties = match event {
        REGISTERED_EVENT | RELEASE_EVENT => {
            let (channel, version) = release(home().as_deref());
            json!({ "install_channel": channel, "product_version": version })
        }
        DAILY_SUMMARY => {
            let sample = [
                "cli_commands_total",
                "cli_commands.other",
                "tool_calls_total",
                "tool_calls.other",
                "computer_actions_total",
                "transports.cli",
                "sessions_started",
                "sessions_ended",
                "sessions_explicit",
                "modalities.window",
            ];
            summary(&sample.map(|name| (name.to_owned(), 1)).into(), DAY)
        }
        "cua_driver_cli_completed" => json!({
            "command": "other", "tool_name": "not_applicable", "operation": "not_applicable",
            "computer_action": false, "client_kind": "not_applicable", "success": true,
            "exit_class": "success", "duration_bucket": "lt_100ms",
        }),
        "cua_driver_mcp_session_started" => in_mode(
            Transport::McpStdio,
            json!({
                "mcp_client": "unknown", "mcp_client_version_major": "unknown",
                "protocol_version": "unknown", "capability_tools": false,
                "capability_roots": false, "capability_sampling": false,
                "capability_experimental": false, "capability_elicitation_form": false,
                "capability_elicitation_url": false, "reported_provider": "unknown",
                "reported_model": "unknown", "reported_agent": "unknown",
                "reported_agent_version_major": "unknown",
            }),
        ),
        "cua_driver_mcp_tool_completed" => in_mode(
            Transport::McpStdio,
            json!({
                "tool_name": "other", "operation": "not_applicable", "computer_action": false,
                "success": true, "error_class": "none", "refusal_code": "none",
                "duration_bucket": "lt_10ms", "output_type": "empty", "output_size_bucket": "0",
            }),
        ),
        "cua_driver_mcp_startup_completed" => in_mode(
            Transport::McpStdio,
            json!({
                "path": "daemon_proxy", "daemon": "already_running", "success": true,
                "reason": "none", "duration_bucket": "lt_100ms",
            }),
        ),
        "cua_driver_agent_session_started" => in_mode(
            Transport::McpStdio,
            json!({
                "declaration": "start_session", "revived": false,
                "concurrent_sessions_bucket": "1", "entry_transport": "mcp_stdio",
                "client_kind": "mcp",
            }),
        ),
        "cua_driver_agent_session_ended" => in_mode(
            Transport::McpStdio,
            json!({
                "end_reason": "explicit", "duration_bucket": "lt_10s",
                "tool_count_bucket": "1_4", "computer_action_count_bucket": "1_4",
                "error_count_bucket": "0", "browser_refusal_count_bucket": "0",
                "had_successful_tool": true, "had_successful_computer_action": true,
                "used_browser": true, "used_cursor_tools": false, "used_recording": false,
                "used_config_write": false, "cursor_outcome_observed": true,
                "cursor_overlay_enabled_at_end": true, "multi_cursor_bucket": "1",
                "observed_multiple_transports": false, "client_kind": "mcp",
            }),
        ),
        GATE_STARTED => gate(true, true),
        GATE_DISMISSED => with(gate(true, true), json!({ "duration_bucket": "2s_9_999ms" })),
        GATE_COMPLETED => with(
            gate(true, true),
            json!({
                "panel_shown": true, "dismissed": false, "resolution": "granted",
                "duration_bucket": "2s_9_999ms",
            }),
        ),
        "cua_driver_update_checked" => json!({
            "source": "cli", "outcome": "available", "target_version": "1.2.3",
            "cache_hit": false,
        }),
        UPDATE_STARTED => update_started(Some("1.2.3"), false),
        UPDATE_COMPLETED => with(
            update_started(Some("1.2.3"), false),
            json!({
                "outcome": "installed", "failure_class": "none",
                "duration_bucket": "2s_9_999ms",
            }),
        ),
        _ => json!({}),
    };
    if matches!(
        event,
        "cua_driver_serve" | GATE_STARTED | GATE_DISMISSED | GATE_COMPLETED
    ) {
        transport = Transport::Daemon;
    }
    let mut payload = payload("redacted-installation-id", event, transport, properties);
    let saved = home().and_then(|home| read_install_id(&home)).is_some();
    payload["properties"]["id_persisted"] = saved.into();
    payload
}

/// `base` with every property of `more`.
fn with(mut base: Value, more: Value) -> Value {
    for (name, value) in more.as_object().into_iter().flatten() {
        base[name] = value.clone();
    }
    base
}

// ── Registration ─────────────────────────────────────────────────────────

/// Register this installation and release if a long-lived command is the
/// first to run them. The user sees the notice before the first request.
pub fn register_first_run() {
    let Some(home) = home().filter(|_| setting().0) else {
        return;
    };
    let registered = home.join(REGISTERED).exists();
    if !registered {
        eprintln!("{NOTICE}");
    }
    if !registered || !home.join(RELEASES).join(VERSION).exists() {
        in_background(|| register(&mut post));
    }
}

/// `telemetry install-event`, which the installers run in the background
/// after showing their own notice.
pub fn capture_install() {
    register(&mut post);
}

type Post<'a> = &'a mut dyn FnMut(&Value) -> Result<(), String>;

fn register(post: Post) {
    let Some(home) = home().filter(|_| setting().0) else {
        return;
    };
    let (channel, version) = release(Some(&home));
    let pending: Vec<_> = [
        (REGISTERED_EVENT, home.join(REGISTERED)),
        (RELEASE_EVENT, home.join(RELEASES).join(&version)),
    ]
    .into_iter()
    .filter(|(_, marker)| !marker.exists())
    .collect();
    // One process at a time, and not again soon after a failure.
    if pending.is_empty() || edit_state(&home, |state| state.take_attempt(unix_now())) != Some(true)
    {
        return;
    }
    for (event, marker) in pending {
        let properties = json!({ "install_channel": channel, "product_version": version });
        if edit_state(&home, |state| state.take_budget(unix_now())) != Some(true)
            || !send(&home, event, Transport::Cli, properties, post)
        {
            return;
        }
        if let Err(error) = write_atomic(&marker, b"1") {
            return debug(&error);
        }
    }
    let _ = std::fs::remove_file(home.join(INSTALL_CHANNEL));
}

/// The install channel and release version, from the installer if it says so.
fn release(home: Option<&Path>) -> (&'static str, String) {
    let version = env_vars::var("CUA_DRIVER_RELEASE_VERSION")
        .map(|version| version.trim().trim_start_matches('v').to_owned())
        .filter(|version| cua_telemetry::schema::is_strict_version(version))
        .unwrap_or_else(|| VERSION.to_owned());
    let channel = env_vars::var("CUA_DRIVER_INSTALL_CHANNEL")
        .or_else(|| std::fs::read_to_string(home?.join(INSTALL_CHANNEL)).ok());
    let channel = [
        "install_script",
        "update_apply",
        "python_package",
        "manual_binary",
    ]
    .into_iter()
    .find(|known| channel.as_deref().map(str::trim) == Some(known))
    .unwrap_or("first_run");
    (channel, version)
}

// ── Delivery ─────────────────────────────────────────────────────────────

fn send(home: &Path, event: &str, transport: Transport, properties: Value, post: Post) -> bool {
    let Some(id) = install_id(home) else {
        return false;
    };
    post(&payload(&id, event, transport, properties))
        .map_err(|error| debug(&error))
        .is_ok()
}

fn execution_mode() -> &'static str {
    let embedded = env_vars::var_os(cua_driver_core::EMBEDDED_ENV);
    if cua_driver_core::is_embedded_sentinel(embedded.as_deref()) {
        "embedded"
    } else {
        "standalone"
    }
}

fn payload(id: &str, event: &str, transport: Transport, event_properties: Value) -> Value {
    static PROCESS: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());
    let properties = json!({
        "telemetry_schema_version": 3,
        "product_version": VERSION,
        "os_family": cua_telemetry::client::os_family(),
        "os_major": cua_telemetry::client::os_major().to_string(),
        "arch": cua_telemetry::client::arch(),
        "is_ci": cua_telemetry::config::is_ci(&env_vars::var),
        "is_synthetic": env_vars::flag("CUA_DRIVER_TELEMETRY_SYNTHETIC").unwrap_or(false),
        "transport": transport.as_str(),
        "process_session_id": *PROCESS,
        // Nothing is sent before the ID is saved.
        "id_persisted": true,
        "$process_person_profile": false,
        // No location lookup from the request IP.
        "$geoip_disable": true,
        "$lib": "cua-driver-rs",
        "$lib_version": VERSION,
    });
    let properties = with(properties, event_properties);
    json!({ "api_key": API_KEY, "event": event, "distinct_id": id, "properties": properties })
}

fn post(payload: &Value) -> Result<(), String> {
    // No unit test may reach the network, whatever the opt-out variables say.
    if cfg!(test) {
        return Err("telemetry delivery is disabled in unit tests".to_owned());
    }
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(3)))
        .build()
        .new_agent()
        .post(CAPTURE_URL)
        .send_json(payload)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

static SENDING: AtomicUsize = AtomicUsize::new(0);

fn in_background(task: impl FnOnce() + Send + 'static) {
    struct Sending;
    impl Drop for Sending {
        fn drop(&mut self) {
            SENDING.fetch_sub(1, Ordering::SeqCst);
        }
    }
    SENDING.fetch_add(1, Ordering::SeqCst);
    let sending = Sending;
    let _ = std::thread::Builder::new()
        .name("cua-telemetry".into())
        .spawn(move || {
            let _sending = sending;
            task();
        });
}

/// Give a request in flight a bounded chance to finish before the process exits.
pub fn flush_pending() {
    let deadline = Instant::now() + Duration::from_millis(750);
    while SENDING.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn unix_now() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |elapsed| elapsed.as_secs())
}

fn debug(error: &dyn std::fmt::Display) {
    tracing::debug!(target: "cua_driver::telemetry", "{error}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env_vars::Overrides;
    use cua_driver_core::server::ServerObserver as _;

    /// Telemetry on, with every file in a temporary home.
    fn isolated() -> (tempfile::TempDir, Overrides) {
        let directory = tempfile::tempdir().unwrap();
        let mut env = Overrides::new();
        for name in cua_telemetry::config::CI_VARIABLES {
            env.unset(name);
        }
        for name in [
            "DO_NOT_TRACK",
            "CUA_DRIVER_RS_TELEMETRY_ENABLED",
            "CUA_TELEMETRY_ENABLED",
            "CUA_TELEMETRY",
            "CUA_DRIVER_INSTALL_CHANNEL",
            "CUA_DRIVER_RELEASE_VERSION",
        ] {
            env.unset(name);
        }
        env.set("CUA_HOME", directory.path().join("cua"));
        env.set("CUA_DRIVER_TELEMETRY_HOME", directory.path().join("driver"));
        (directory, env)
    }

    fn state(home: &Path) -> State {
        serde_json::from_slice(&std::fs::read(home.join(STATE)).unwrap()).unwrap()
    }

    #[test]
    fn the_strongest_switch_decides() {
        let (directory, mut env) = isolated();
        assert_eq!(setting(), (true, "default"));
        env.set("CI", "true");
        assert_eq!(setting(), (false, "ci"));
        run_set_enabled(true);
        assert_eq!(setting(), (false, "ci"));
        env.unset("CI");
        assert_eq!(setting(), (true, "persisted"));
        run_set_enabled(false);
        assert_eq!(setting(), (false, "persisted"));
        run_set_enabled(true);
        cua_telemetry::config::write_config_value(&directory.path().join("cua"), false).unwrap();
        assert_eq!(setting(), (false, "shared_config"));
        for (name, value, expected) in [
            ("CUA_TELEMETRY", "1", (true, "environment_shared")),
            ("CUA_TELEMETRY", "0", (false, "environment_shared")),
            (
                "CUA_TELEMETRY_ENABLED",
                "true",
                (true, "environment_compat"),
            ),
            (
                "CUA_DRIVER_RS_TELEMETRY_ENABLED",
                "0",
                (false, "environment"),
            ),
            (
                "CUA_DRIVER_RS_TELEMETRY_ENABLED",
                "1",
                (true, "environment"),
            ),
            ("DO_NOT_TRACK", "0", (true, "environment")),
            ("DO_NOT_TRACK", "1", (false, "do_not_track")),
        ] {
            env.set(name, value);
            assert_eq!(setting(), expected, "{name}={value}");
        }
    }

    #[test]
    fn a_damaged_config_never_turns_telemetry_back_on() {
        let (_directory, _env) = isolated();
        let home = home().unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let config = home.join(CONFIG);
        for (saved, expected) in [
            ("{\"telemetry_enabled\": false,}", (false, "invalid_config")),
            ("{\"telemetry_enabled\": fal", (false, "invalid_config")),
            ("[]", (false, "invalid_config")),
            ("{\"telemetry_enabled\": null}", (false, "invalid_config")),
            ("{\"telemetry_enabled\": 0}", (false, "invalid_config")),
            (
                "{\"telemetry_enabled\": \"never\"}",
                (false, "invalid_config"),
            ),
            ("{\"telemetry_enabled\": \"false\"}", (false, "persisted")),
            ("{\"telemetry_enabled\": \"on\"}", (true, "persisted")),
            // Nothing was chosen in these.
            ("{\"max_image_dimension\": 800}", (true, "default")),
            (" \n", (true, "default")),
        ] {
            std::fs::write(&config, saved).unwrap();
            assert_eq!(setting(), expected, "{saved}");
        }

        std::fs::write(&config, "{\"telemetry_enabled\": false,}").unwrap();
        register(&mut |_| panic!("sent after an opt-out"));
        record_cli_completed("status", 0);
        assert!(!home.join(INSTALL_ID).exists());
        assert!(!home.join(STATE).exists());

        // It exists but cannot be read.
        std::fs::remove_file(&config).unwrap();
        std::fs::create_dir(&config).unwrap();
        assert_eq!(setting(), (false, "invalid_config"));
    }

    #[test]
    fn an_opt_out_writes_and_sends_nothing() {
        let (_directory, mut env) = isolated();
        env.set("CUA_TELEMETRY", "0");
        record_cli_completed("status", 0);
        register(&mut |_| panic!("sent while disabled"));
        deliver(GATE_STARTED, Transport::Daemon, json!({}), &mut |_| {
            panic!("sent while disabled")
        });
        let observer = Observer::default();
        observer.on_agent_call("work", true, Transport::Daemon);
        observer.on_agent_session_ended("work");
        assert!(!home().unwrap().exists());
    }

    #[test]
    fn registration_is_marked_only_once_it_is_delivered() {
        let (_directory, mut env) = isolated();
        env.set("CUA_DRIVER_INSTALL_CHANNEL", "python_package");
        env.set("CUA_DRIVER_RELEASE_VERSION", "../../escape");
        let home = home().unwrap();
        let mut attempts = 0;
        register(&mut |_| {
            attempts += 1;
            Err("offline".into())
        });
        // A failure backs off instead of retrying on every start.
        register(&mut |_| panic!("retried at once"));
        assert_eq!(attempts, 1);
        assert!(!home.join(REGISTERED).exists());

        edit_state(&home, |state| state.last_attempt = None);
        let mut sent = Vec::new();
        let mut post = |payload: &Value| {
            sent.push(payload.clone());
            Ok(())
        };
        register(&mut post);
        register(&mut post);
        let events: Vec<_> = sent
            .iter()
            .map(|payload| payload["event"].clone())
            .collect();
        assert_eq!(
            events,
            [
                "cua_driver_installation_registered",
                "cua_driver_release_installed"
            ]
        );
        assert_eq!(sent[0]["distinct_id"], sent[1]["distinct_id"]);
        assert_eq!(sent[1]["properties"]["install_channel"], "python_package");
        assert_eq!(sent[1]["properties"]["product_version"], VERSION);
        assert!(home.join(REGISTERED).exists());
        assert!(home.join(RELEASES).join(VERSION).exists());
    }

    #[test]
    fn reset_erases_identity_and_markers_but_keeps_the_preference() {
        let (_directory, _env) = isolated();
        let home = home().unwrap();
        run_set_enabled(true);
        register(&mut |_| Ok(()));
        let id = read_install_id(&home).unwrap();
        run_reset_id();
        let status = status();
        assert_eq!((status.enabled, status.source), (true, "persisted"));
        assert!(status.installation_id.is_none());
        for name in [REGISTERED, RELEASES, STATE] {
            assert!(!home.join(name).exists(), "{name}");
        }
        assert_ne!(install_id(&home).unwrap(), id);
    }

    #[test]
    fn counts_hold_only_fixed_names() {
        let (_directory, _env) = isolated();
        let outcome = |tool: &str, error_class| ToolCompletionObservation {
            tool_name: tool.into(),
            operation: cua_driver_core::server::ToolOperation::NotApplicable,
            computer_action: true,
            success: error_class == ToolErrorClass::None,
            error_class,
            refusal_code: cua_driver_core::server::ToolRefusalCode::None,
            duration_bucket: cua_driver_core::server::DurationBucket::Under10Ms,
            output_type: cua_driver_core::server::OutputType::Empty,
            output_size_bucket: cua_driver_core::server::OutputSizeBucket::Empty,
        };
        record_tool(&outcome("click", ToolErrorClass::None), Transport::Daemon);
        record_tool(
            &outcome("my secret", ToolErrorClass::UnknownTool),
            Transport::Cli,
        );
        record_cli_completed("computer", 1);
        let reported = summary(&state(&home().unwrap()).counts, DAY);
        for (name, expected) in [
            ("window_duration_secs", json!(DAY)),
            ("cli_commands", json!({"computer": 1})),
            ("cli_commands_total", json!(1)),
            ("cli_errors_total", json!(1)),
            ("computer_actions_total", json!(2)),
            ("tool_calls", json!({"click": 1, "other": 1})),
            ("tool_calls_total", json!(2)),
            ("tool_errors_total", json!(1)),
            ("transports", json!({"cli": 2, "daemon": 1})),
            // Nothing counted is a zero, not a missing property.
            ("sessions_started", json!(0)),
            ("modalities", json!({})),
        ] {
            assert_eq!(reported[name], expected, "{name}");
        }
        for (name, expected) in [
            (Some("Claude Code"), "claude_code"),
            (Some("Visual Studio Code"), "vscode"),
            (Some("pi/1.0"), "pi"),
            (Some("a private person's client"), "other"),
            (Some(" "), "unknown"),
            (None, "unknown"),
        ] {
            assert_eq!(client(name), expected, "{name:?}");
        }
    }

    #[test]
    fn sessions_startups_and_update_checks_reach_the_summary() {
        let (_directory, _env) = isolated();
        let observer = Observer::default();
        for _ in 0..2 {
            observer.on_agent_call("my secret", true, Transport::McpStdio);
            observer.on_agent_call_completed("my secret", &["window", "browser"]);
        }
        observer.on_agent_call("cli-1", false, Transport::Daemon);
        observer.on_agent_session_ended("my secret");
        observer.on_agent_session_ended("my secret");
        observer.on_agent_session_ended("never seen");
        capture_mcp_startup(true);
        capture_mcp_startup(false);
        for newer in [Some(true), Some(false), None] {
            capture_update_check(newer);
        }
        let saved = std::fs::read_to_string(home().unwrap().join(STATE)).unwrap();
        assert!(!saved.contains("secret"));
        let reported = summary(&state(&home().unwrap()).counts, DAY);
        for (name, expected) in [
            ("sessions_started", json!(2)),
            ("sessions_explicit", json!(1)),
            ("sessions_implicit", json!(1)),
            ("sessions_ended", json!(1)),
            ("modalities", json!({"browser": 1, "window": 1})),
            ("mcp_startups_total", json!(2)),
            ("mcp_startup_errors", json!(1)),
            ("update_checks_total", json!(3)),
            ("update_checks_available", json!(1)),
            ("update_checks_unavailable", json!(1)),
            ("transports", json!({"mcp_stdio": 1, "daemon": 1})),
        ] {
            assert_eq!(reported[name], expected, "{name}");
        }
    }

    #[test]
    fn single_events_share_one_daily_budget() {
        let (_directory, _env) = isolated();
        let mut sent = Vec::new();
        let mut post = |payload: &Value| {
            sent.push(payload.clone());
            Ok(())
        };
        register(&mut post);
        for _ in 0..DAILY_EVENTS {
            let properties = update_started(Some("not a version /home/me"), true);
            deliver(UPDATE_STARTED, Transport::Cli, properties, &mut post);
        }
        assert_eq!(sent.len() as u64, DAILY_EVENTS);
        let last = &sent.last().unwrap()["properties"];
        assert_eq!(last["target_version"], "unknown");
        assert_eq!(last["daemon_was_running"], true);
        assert_eq!(last["transport"], "cli");

        let mut state = state(&home().unwrap());
        let now = unix_now();
        assert!(!state.take_budget(now));
        assert!(state.take_budget(now + DAY));
    }

    #[test]
    fn a_disabled_or_test_capture_never_blocks_its_caller() {
        let (_directory, _env) = isolated();
        capture_gate_started(true, false);
        capture_gate_dismissed(true, false, Duration::ZERO);
        capture_gate_completed(true, false, true, true, true, Duration::from_secs(3));
        capture_update_started("1.2.3", false);
        capture_update_applied(None, "failed", "check_failed", false, Duration::ZERO);
        flush_pending();
    }

    #[test]
    fn inspect_samples_every_event_without_identity_or_state() {
        let (_directory, _env) = isolated();
        for event in EVENTS {
            let sample = inspect(event);
            assert_eq!(sample["event"], event);
            assert_eq!(sample["distinct_id"], "redacted-installation-id");
            let properties = &sample["properties"];
            assert_eq!(properties["telemetry_schema_version"], 3);
            assert_eq!(properties["$geoip_disable"], true);
            assert_eq!(properties["id_persisted"], false);
            assert!(properties["transport"].is_string());
        }
        assert!(!home().unwrap().exists());
        let gate = &inspect(GATE_COMPLETED)["properties"];
        assert_eq!(gate["transport"], "daemon");
        assert_eq!(gate["resolution"], "granted");
        let session = inspect("cua_driver_agent_session_ended");
        assert_eq!(session["properties"]["execution_mode"], "standalone");
        assert_eq!(session["properties"]["transport"], "mcp_stdio");
        let summary = inspect(DAILY_SUMMARY);
        for name in TOTALS.iter().chain(&GROUPS) {
            assert!(!summary["properties"][name].is_null(), "{name}");
        }
    }

    #[test]
    fn a_summary_is_daily_and_survives_a_lost_request() {
        let mut state = State::default();
        add(&mut state.counts, "serve_starts");
        assert_eq!(state.take_summary(1_000), None);
        let now = 1_000 + DAY;
        let lost = state.take_summary(now).unwrap();
        assert_eq!(lost.window, DAY);
        // Counted while the request was in flight, then reported with it.
        add(&mut state.counts, "serve_starts");
        assert_eq!(state.take_summary(now + RETRY_AFTER - 1), None);
        let retry = now + RETRY_AFTER;
        let sent = state.take_summary(retry).unwrap();
        assert_eq!(sent.counts["serve_starts"], 2);
        assert_eq!(sent.window, DAY + RETRY_AFTER);
        // A late answer to the first request must not remove anything.
        state.delivered(&lost);
        assert_eq!(state.counts["serve_starts"], 2);
        add(&mut state.counts, "serve_starts");
        state.delivered(&sent);
        assert_eq!(state.counts["serve_starts"], 1);
        assert_eq!(state.take_summary(retry + DAY - 1), None);
        assert!(state.take_summary(retry + DAY).is_some());
    }

    #[test]
    fn a_clock_that_moved_back_does_not_block_delivery() {
        let mut state = State::default();
        assert!(state.take_attempt(1_000_000));
        assert!(!state.take_attempt(1_000_001));
        assert!(state.take_attempt(500));
    }
}

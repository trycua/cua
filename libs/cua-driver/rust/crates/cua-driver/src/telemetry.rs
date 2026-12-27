// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Content-free product telemetry.
//!
//! On by default outside CI. The first of these that is set decides:
//! `DO_NOT_TRACK`, `CUA_DRIVER_RS_TELEMETRY_ENABLED`, `CUA_TELEMETRY_ENABLED`,
//! `CUA_TELEMETRY`, an opt-out saved by any Cua program or by
//! `cua-driver telemetry disable`, CI, then the saved opt-in.
//!
//! Three events exist. `cua_driver_installation_registered` and
//! `cua_driver_release_installed` are sent once each per installation and
//! release. Everything else is counted in a local file and sent as one
//! `cua_driver_daily_summary` per 24 hours. An installation sends at most ten
//! events a day.
//!
//! Counters take only fixed names: never prompts, tool arguments or results,
//! typed text, screenshots, app or window names, URLs, paths or raw errors.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cua_driver_core::protocol::InitializeMetadata;
use cua_driver_core::server::{ToolCompletionObservation, ToolErrorClass};
use cua_driver_core::session::{
    CaptureModality, CursorOutcomeObservation, SessionDeclaration, SessionEndReason,
    SessionStartObservation, SessionTransport as Transport,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::env_vars;

const CAPTURE_URL: &str = "https://eu.i.posthog.com/capture/";
const API_KEY: &str = "phc_eSkLnbLxsnYFaXksif1ksbrNzYlJShr35miFLDppF14";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const DAY: u64 = 24 * 60 * 60;
const RETRY_AFTER: u64 = 60 * 60;
const EVENTS_PER_DAY: u32 = 10;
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
    let saved = home().and_then(|home| read_config(&home)["telemetry_enabled"].as_bool());
    match saved {
        Some(false) => (false, "persisted"),
        _ if cua_telemetry::config::is_ci(&env_vars::var) => (false, "ci"),
        Some(true) => (true, "persisted"),
        None => (true, "default"),
    }
}

fn home() -> Option<PathBuf> {
    crate::bundle::app_paths().telemetry_dir
}

/// The home released builds used before `.cua-driver`.
fn legacy_home() -> Option<PathBuf> {
    let overridden = env_vars::var_os("CUA_DRIVER_TELEMETRY_HOME").is_some();
    if overridden || crate::bundle::is_local_installation() {
        return None;
    }
    Some(crate::bundle::app_paths().user_home?.join(".cua-driver-rs"))
}

fn read_config(home: &Path) -> Value {
    std::fs::read(home.join(CONFIG))
        .ok()
        .and_then(|json| serde_json::from_slice(&json).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

// ── `cua-driver telemetry` ───────────────────────────────────────────────

pub fn run_set_enabled(enabled: bool) {
    let save = || -> std::io::Result<()> {
        let home = home().ok_or(std::io::ErrorKind::NotFound)?;
        let mut config = read_config(&home);
        config["telemetry_enabled"] = enabled.into();
        write_atomic(&home.join(CONFIG), format!("{config:#}").as_bytes())
    };
    if let Err(error) = save() {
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
    pub registration_recorded: bool,
    pub current_release_recorded: bool,
}

pub fn status() -> Status {
    let (enabled, source) = setting();
    let recorded = |name: PathBuf| home().is_some_and(|home| home.join(name).exists());
    Status {
        enabled,
        source,
        installation_id: home()
            .and_then(|home| read_install_id(&home))
            .map(|id| format!("{}…", &id[..8])),
        registration_recorded: recorded(REGISTERED.into()),
        current_release_recorded: recorded(Path::new(RELEASES).join(VERSION)),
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
    println!("Registration recorded: {}", status.registration_recorded);
    println!(
        "Current release recorded: {}",
        status.current_release_recorded
    );
}

pub fn run_reset_id() {
    if let Err(error) = reset(home().into_iter().chain(legacy_home())) {
        eprintln!("cua-driver: failed to reset telemetry ID: {error}");
        crate::cli::exit(1);
    }
    println!("Telemetry installation ID and event markers erased. The enable/disable preference was retained.");
}

fn reset(homes: impl Iterator<Item = PathBuf>) -> std::io::Result<()> {
    for home in homes.filter(|home| home.is_dir()) {
        let _lock = lock(&home)?;
        for name in [INSTALL_ID, REGISTERED, INSTALL_CHANNEL, STATE] {
            absent_is_ok(std::fs::remove_file(home.join(name)))?;
        }
        absent_is_ok(std::fs::remove_dir_all(home.join(RELEASES)))?;
    }
    Ok(())
}

fn absent_is_ok(result: std::io::Result<()>) -> std::io::Result<()> {
    result.or_else(|error| match error.kind() {
        std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(error),
    })
}

// ── Local state ──────────────────────────────────────────────────────────

/// A total, or totals by fixed name.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
enum Count {
    Total(u64),
    By(BTreeMap<String, u64>),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Counts(BTreeMap<String, Count>);

impl Counts {
    fn add(&mut self, name: &str) {
        if let Count::Total(total) = self.0.entry(name.into()).or_insert(Count::Total(0)) {
            *total += 1;
        }
    }

    fn add_by(&mut self, name: &str, key: &str) {
        let empty = || Count::By(BTreeMap::new());
        if let Count::By(totals) = self.0.entry(name.into()).or_insert_with(empty) {
            *totals.entry(key.into()).or_default() += 1;
        }
    }

    /// Remove what a delivered summary already reported.
    fn subtract(&mut self, sent: &Self) {
        for (name, sent) in &sent.0 {
            match (self.0.get_mut(name), sent) {
                (Some(Count::Total(total)), Count::Total(sent)) => {
                    *total = total.saturating_sub(*sent);
                }
                (Some(Count::By(totals)), Count::By(sent)) => {
                    for (key, sent) in sent {
                        if let Some(total) = totals.get_mut(key) {
                            *total = total.saturating_sub(*sent);
                        }
                    }
                    totals.retain(|_, total| *total > 0);
                }
                _ => {}
            }
        }
        self.0.retain(|_, count| match count {
            Count::Total(total) => *total > 0,
            Count::By(totals) => !totals.is_empty(),
        });
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    window_started_epoch_secs: Option<u64>,
    last_flush_attempt_epoch_secs: Option<u64>,
    last_registration_attempt_epoch_secs: Option<u64>,
    budget_window_started_epoch_secs: Option<u64>,
    budget_events_sent: u32,
    counts: Counts,
}

/// Whether `period` seconds passed since `since`. A clock that moved back
/// counts as passed, so it cannot hold anything up.
fn passed(since: Option<u64>, now: u64, period: u64) -> bool {
    since.is_none_or(|since| now.checked_sub(since).is_none_or(|age| age >= period))
}

impl State {
    fn take_budget(&mut self, now: u64) -> bool {
        if passed(self.budget_window_started_epoch_secs, now, DAY) {
            self.budget_window_started_epoch_secs = Some(now);
            self.budget_events_sent = 0;
        }
        let allowed = self.budget_events_sent < EVENTS_PER_DAY;
        self.budget_events_sent += u32::from(allowed);
        allowed
    }

    /// The daily summary's properties, when one is due. The counts stay on
    /// disk until [`State::confirm_summary`], so a lost request loses nothing.
    fn claim_summary(&mut self, now: u64) -> Option<Counts> {
        let started = *self.window_started_epoch_secs.get_or_insert(now);
        let due = passed(Some(started), now, DAY)
            && passed(self.last_flush_attempt_epoch_secs, now, RETRY_AFTER);
        if !due || !self.take_budget(now) {
            return None;
        }
        self.last_flush_attempt_epoch_secs = Some(now);
        Some(self.counts.clone())
    }

    /// `attempt` is when the delivered summary was claimed.
    fn confirm_summary(&mut self, sent: &Counts, attempt: u64) {
        // Anything else is a duplicate, or `reset-id` ran in between.
        if self.last_flush_attempt_epoch_secs == Some(attempt) {
            self.counts.subtract(sent);
            self.last_flush_attempt_epoch_secs = None;
            self.window_started_epoch_secs = Some(attempt);
        }
    }
}

/// Lock the state without holding up the caller for long.
fn lock(home: &Path) -> std::io::Result<File> {
    std::fs::create_dir_all(home)?;
    let mut options = OpenOptions::new();
    let file = options
        .create(true)
        .truncate(false)
        .write(true)
        .open(home.join(STATE_LOCK))?;
    let deadline = Instant::now() + Duration::from_millis(50);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(error) if Instant::now() >= deadline => return Err(error.into()),
            Err(_) => std::thread::sleep(Duration::from_millis(2)),
        }
    }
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
    read_install_id(home).or_else(|| {
        let create = || -> std::io::Result<String> {
            let _lock = lock(home)?;
            // Another process may have created it first.
            if let Some(id) = read_install_id(home) {
                return Ok(id);
            }
            let id = legacy_home()
                .and_then(|legacy| read_install_id(&legacy))
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            write_atomic(&home.join(INSTALL_ID), id.as_bytes())?;
            Ok(id)
        };
        create().map_err(|error| debug(&error)).ok()
    })
}

// ── Captures ─────────────────────────────────────────────────────────────

/// Count one use, and send the daily summary when it is due.
fn record(transport: Option<Transport>, count: impl FnOnce(&mut Counts)) {
    if !setting().0 {
        return;
    }
    let Some(home) = home() else { return };
    let now = unix_now();
    let claimed = edit_state(&home, |state| {
        count(&mut state.counts);
        if let Some(transport) = transport {
            state.counts.add_by("transports", transport.as_str());
        }
        state.claim_summary(now)
    });
    if let Some(sent) = claimed.flatten() {
        in_background(move || {
            let properties = json!(sent);
            if send(&home, "cua_driver_daily_summary", properties, &mut post) {
                edit_state(&home, |state| state.confirm_summary(&sent, now));
            }
        });
    }
}

pub fn record_cli_completed(command: &str, exit_code: i32) {
    record(Some(Transport::Cli), |counts| {
        counts.add("cli_commands_total");
        counts.add_by("cli_commands", command);
        if exit_code != 0 {
            counts.add("cli_errors_total");
        }
    });
}

pub fn capture_serve_start() {
    record(Some(Transport::Daemon), |counts| counts.add("serve_starts"));
}

pub fn capture_mcp_startup_completed(success: bool) {
    record(None, |counts| {
        counts.add("mcp_startups_total");
        if !success {
            counts.add("mcp_startup_errors");
        }
    });
}

pub fn capture_tool_completed(outcome: &ToolCompletionObservation, transport: Transport) {
    // A name counts only when it is a canonical tool; anything else is input.
    let known = !matches!(
        outcome.error_class,
        ToolErrorClass::UnknownTool | ToolErrorClass::InvalidParams
    ) && !cua_driver_core::tool::default_capabilities_for(&outcome.tool_name)
        .is_empty();
    let tool = if known { &outcome.tool_name } else { "other" };
    record(Some(transport), |counts| {
        counts.add("tool_calls_total");
        counts.add_by("tool_calls", tool);
        if !outcome.success {
            counts.add("tool_errors_total");
        }
        if outcome.computer_action && !outcome.refusal_code.is_refusal() {
            counts.add("computer_actions_total");
        }
    });
}

/// Observe MCP clients, sessions and tool calls served by this process.
pub fn register_observers() {
    let _ = cua_driver_core::server::set_stdio_observer(Arc::new(Observer));
    let _ = cua_driver_core::session::set_session_observer(Arc::new(Observer));
}

struct Observer;

impl cua_driver_core::server::StdioObserver for Observer {
    fn on_session_started(&self, metadata: InitializeMetadata) {
        static SEEN: AtomicBool = AtomicBool::new(false);
        if !SEEN.swap(true, Ordering::Relaxed) {
            record(Some(Transport::McpStdio), |counts| {
                counts.add("mcp_sessions_started");
                counts.add_by("mcp_clients", client(metadata.client_name.as_deref()));
            });
        }
    }

    fn on_tool_completed(&self, outcome: ToolCompletionObservation) {
        capture_tool_completed(&outcome, Transport::McpStdio);
    }
}

impl cua_driver_core::session::SessionObserver for Observer {
    fn on_session_started(&self, _: &str, observation: SessionStartObservation) {
        record(Some(observation.transport), |counts| {
            counts.add("sessions_started");
            counts.add(match observation.declaration {
                SessionDeclaration::StartSession => "sessions_explicit",
                SessionDeclaration::ImplicitFirstAction => "sessions_implicit",
            });
        });
    }

    // Tool calls are counted where they are dispatched.
    fn on_tool_completed(
        &self,
        _: &str,
        _: Transport,
        _: bool,
        _: Option<CaptureModality>,
        _: &ToolCompletionObservation,
    ) {
    }

    fn on_session_ended(&self, _: &str, _: SessionEndReason, _: Option<CursorOutcomeObservation>) {
        record(None, |counts| counts.add("sessions_ended"));
    }
}

/// The self-reported MCP client name as one of a fixed set.
fn client(name: Option<&str>) -> &'static str {
    let name = name.unwrap_or_default().trim().to_ascii_lowercase();
    for (needle, client) in [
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
        if name.contains(needle) {
            return client;
        }
    }
    match name.split(['/', ' ']).next() {
        Some("") | None => "unknown",
        Some("pi") => "pi",
        _ => "other",
    }
}

// ── Registration ─────────────────────────────────────────────────────────

/// Register this installation and release if a long-lived command is the
/// first to run them. The user sees the notice before the first request.
pub fn register_first_run() {
    let status = status();
    if status.enabled && !(status.registration_recorded && status.current_release_recorded) {
        if !status.registration_recorded {
            eprintln!("{NOTICE}");
        }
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
    let version = env_vars::var("CUA_DRIVER_RELEASE_VERSION")
        .map(|version| version.trim().trim_start_matches('v').to_owned())
        .filter(|version| cua_telemetry::schema::is_strict_version(version))
        .unwrap_or_else(|| VERSION.to_owned());
    let channel = env_vars::var("CUA_DRIVER_INSTALL_CHANNEL")
        .or_else(|| std::fs::read_to_string(home.join(INSTALL_CHANNEL)).ok());
    let channel = [
        "install_script",
        "update_apply",
        "python_package",
        "manual_binary",
    ]
    .into_iter()
    .find(|known| channel.as_deref().map(str::trim) == Some(known))
    .unwrap_or("first_run");
    let pending: Vec<_> = [
        ("cua_driver_installation_registered", home.join(REGISTERED)),
        (
            "cua_driver_release_installed",
            home.join(RELEASES).join(&version),
        ),
    ]
    .into_iter()
    .filter(|(_, marker)| !marker.exists())
    .collect();
    // One process at a time, and not again soon after a failure.
    let now = unix_now();
    let claimed = !pending.is_empty()
        && edit_state(&home, |state| {
            let due = passed(state.last_registration_attempt_epoch_secs, now, RETRY_AFTER);
            state.last_registration_attempt_epoch_secs = Some(now);
            due
        }) == Some(true);
    if !claimed {
        return;
    }
    for (event, marker) in pending {
        let properties = json!({ "install_channel": channel, "product_version": version });
        let allowed = edit_state(&home, |state| state.take_budget(now)) == Some(true);
        if !allowed || !send(&home, event, properties, post) {
            return;
        }
        if let Err(error) = write_atomic(&marker, b"1") {
            return debug(&error);
        }
    }
    let _ = std::fs::remove_file(home.join(INSTALL_CHANNEL));
    edit_state(&home, |state| {
        state.last_registration_attempt_epoch_secs = None
    });
}

// ── Delivery ─────────────────────────────────────────────────────────────

fn send(home: &Path, event: &str, properties: Value, post: Post) -> bool {
    let Some(id) = install_id(home) else {
        return false;
    };
    post(&payload(&id, event, properties))
        .map_err(|error| debug(&error))
        .is_ok()
}

fn payload(id: &str, event: &str, event_properties: Value) -> Value {
    static PROCESS: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());
    let embedded = env_vars::var_os(cua_driver_core::EMBEDDED_ENV);
    let embedded = cua_driver_core::is_embedded_sentinel(embedded.as_deref());
    let mut properties = json!({
        "telemetry_schema_version": 4,
        "product_version": VERSION,
        "os_family": cua_telemetry::client::os_family(),
        "os_major": cua_telemetry::client::os_major().to_string(),
        "arch": cua_telemetry::client::arch(),
        "is_ci": cua_telemetry::config::is_ci(&env_vars::var),
        "is_synthetic": env_vars::flag("CUA_DRIVER_TELEMETRY_SYNTHETIC").unwrap_or(false),
        "execution_mode": if embedded { "embedded" } else { "standalone" },
        "process_session_id": *PROCESS,
        "$process_person_profile": false,
        // No location lookup from the request IP.
        "$geoip_disable": true,
        "$lib": "cua-driver-rs",
        "$lib_version": VERSION,
    });
    for (name, value) in event_properties.as_object().into_iter().flatten() {
        properties[name] = value.clone();
    }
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
pub fn flush_pending(timeout: Duration) {
    let deadline = Instant::now() + timeout;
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
    fn an_opt_out_writes_and_sends_nothing() {
        let (_directory, mut env) = isolated();
        env.set("CUA_TELEMETRY", "0");
        record_cli_completed("status", 0);
        register(&mut |_| panic!("sent while disabled"));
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
        assert!(!status().registration_recorded);

        edit_state(&home, |state| {
            state.last_registration_attempt_epoch_secs = Some(1)
        });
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
        let status = status();
        assert!(status.registration_recorded && status.current_release_recorded);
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
        assert!(status.installation_id.is_none() && !status.registration_recorded);
        assert!(!status.current_release_recorded && !home.join(STATE).exists());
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
        capture_tool_completed(&outcome("click", ToolErrorClass::None), Transport::Daemon);
        capture_tool_completed(
            &outcome("my secret", ToolErrorClass::UnknownTool),
            Transport::Cli,
        );
        record_cli_completed("call", 1);
        assert_eq!(
            json!(state(&home().unwrap()).counts),
            json!({
                "cli_commands": {"call": 1}, "cli_commands_total": 1, "cli_errors_total": 1,
                "computer_actions_total": 2, "tool_calls": {"click": 1, "other": 1},
                "tool_calls_total": 2, "tool_errors_total": 1,
                "transports": {"cli": 2, "daemon": 1},
            })
        );
        for (name, expected) in [
            (Some("Claude Code"), "claude_code"),
            (Some("pi/1.0"), "pi"),
            (Some("pineapple of a private person"), "other"),
            (None, "unknown"),
        ] {
            assert_eq!(client(name), expected);
        }
    }

    #[test]
    fn a_summary_is_daily_and_survives_a_lost_request() {
        let mut state = State::default();
        state.counts.add("serve_starts");
        assert_eq!(state.claim_summary(1_000), None);
        let sent = state.claim_summary(1_000 + DAY).unwrap();
        // Not delivered: it backs off, then reports the same counts and later ones.
        assert_eq!(state.claim_summary(1_001 + DAY), None);
        state.counts.add("serve_starts");
        let retry = 1_000 + DAY + RETRY_AFTER;
        let resent = state.claim_summary(retry).unwrap();
        assert_eq!(json!(resent), json!({"serve_starts": 2}));
        // Counts added while the request was in flight stay for the next day.
        state.counts.add_by("tool_calls", "click");
        state.confirm_summary(&sent, 1_000 + DAY);
        state.confirm_summary(&resent, retry);
        assert_eq!(json!(state.counts), json!({"tool_calls": {"click": 1}}));
        assert_eq!(state.claim_summary(retry + DAY - 1), None);
        assert!(state.claim_summary(retry + DAY).is_some());
    }

    #[test]
    fn an_installation_sends_at_most_ten_events_a_day() {
        let mut state = State::default();
        let allowed = (0..20)
            .filter(|second| state.take_budget(1_000 + second))
            .count();
        assert_eq!(allowed, 10);
        assert!(state.take_budget(1_000 + DAY));
    }

    #[test]
    fn concurrent_processes_share_one_identity_and_lose_no_counts() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        std::fs::write(home.join(STATE), "not json").unwrap();
        let ids: Vec<_> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        while edit_state(home, |state| state.counts.add("serve_starts")).is_none() {
                        }
                        std::iter::repeat_with(|| install_id(home)).flatten().next()
                    })
                })
                .collect();
            threads
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect()
        });
        assert!(ids.iter().all(|id| *id == ids[0]));
        assert_eq!(json!(state(home).counts), json!({"serve_starts": 4}));
    }

    #[test]
    fn a_payload_names_no_person_or_place() {
        let (_directory, mut env) = isolated();
        env.set("CUA_DRIVER_TELEMETRY_SYNTHETIC", "1");
        let payload = payload("id", "cua_driver_daily_summary", json!({"serve_starts": 1}));
        let properties = payload["properties"].as_object().unwrap();
        assert_eq!(properties["$geoip_disable"], true);
        assert_eq!(properties["$process_person_profile"], false);
        assert_eq!(properties["is_synthetic"], true);
        assert_eq!(properties["serve_starts"], 1);
        assert!(!properties.contains_key("$ip") && !payload.to_string().contains("/home/"));
    }
}

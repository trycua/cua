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
//! `cua_driver_daily_summary` per 24 hours. An installation starts at most one
//! delivery every three hours.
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
use cua_driver_core::session::SessionTransport as Transport;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::env_vars;

const CAPTURE_URL: &str = "https://eu.i.posthog.com/capture/";
const API_KEY: &str = "phc_eSkLnbLxsnYFaXksif1ksbrNzYlJShr35miFLDppF14";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const DAY: u64 = 24 * 60 * 60;
const RETRY_AFTER: u64 = 3 * 60 * 60;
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

/// Totals by fixed name. `group.name` is reported as `{"group": {"name": _}}`.
type Counts = BTreeMap<String, u64>;

fn add(counts: &mut Counts, name: impl Into<String>) {
    *counts.entry(name.into()).or_default() += 1;
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    /// When the current counts began.
    since: Option<u64>,
    last_attempt: Option<u64>,
    counts: Counts,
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

    /// Take the counts of a finished day when a summary is due.
    fn take_summary(&mut self, now: u64) -> Option<Counts> {
        let since = *self.since.get_or_insert(now);
        if !passed(since, now, DAY) || !self.take_attempt(now) {
            return None;
        }
        self.since = Some(now);
        Some(std::mem::take(&mut self.counts))
    }

    /// Put undelivered counts back and leave the summary due.
    fn restore(&mut self, unsent: Counts) {
        self.since = Some(0);
        for (name, count) in unsent {
            *self.counts.entry(name).or_default() += count;
        }
    }
}

fn summary(counts: &Counts) -> Value {
    let mut properties = json!({});
    for (name, count) in counts {
        match name.split_once('.') {
            Some((group, name)) => properties[group][name] = json!(count),
            None => properties[name] = json!(count),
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
        let transport = format!("transports.{}", transport.as_str());
        add(&mut state.counts, transport);
        state.take_summary(now)
    });
    if let Some(counts) = due.flatten() {
        in_background(move || {
            let event = "cua_driver_daily_summary";
            if !send(&home, event, summary(&counts), &mut post) {
                edit_state(&home, |state| state.restore(counts));
            }
        });
    }
}

pub fn record_cli_completed(command: &str, exit_code: i32) {
    let command = format!("cli_commands.{command}");
    let names = ["cli_commands_total", &command, "cli_errors_total"];
    record(Transport::Cli, &names[..2 + usize::from(exit_code != 0)]);
}

pub fn capture_serve_start() {
    record(Transport::Daemon, &["serve_starts"]);
}

pub fn capture_mcp_start() {
    record(Transport::McpStdio, &["mcp_starts"]);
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
    record(transport, &names);
}

/// Observe the MCP clients and tool calls this process serves.
pub fn register_observer() {
    let _ = cua_driver_core::server::set_server_observer(Arc::new(Observer));
}

struct Observer;

impl cua_driver_core::server::ServerObserver for Observer {
    fn on_session_started(&self, metadata: InitializeMetadata) {
        static SEEN: AtomicBool = AtomicBool::new(false);
        if !SEEN.swap(true, Ordering::Relaxed) {
            let client = format!("mcp_clients.{}", client(metadata.client_name.as_deref()));
            record(Transport::McpStdio, &["mcp_sessions_started", &client]);
        }
    }

    fn on_tool_completed(&self, outcome: ToolCompletionObservation, transport: Transport) {
        record_tool(&outcome, transport);
    }
}

/// The self-reported MCP client name as one of a fixed set.
fn client(name: Option<&str>) -> &'static str {
    let name = name.unwrap_or_default().to_ascii_lowercase();
    [
        "claude", "codex", "cursor", "windsurf", "vscode", "zed", "openclaw", "opencode", "hermes",
    ]
    .into_iter()
    .find(|known| name.contains(known))
    .unwrap_or("other")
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
    if pending.is_empty() || edit_state(&home, |state| state.take_attempt(unix_now())) != Some(true)
    {
        return;
    }
    for (event, marker) in pending {
        let properties = json!({ "install_channel": channel, "product_version": version });
        if !send(&home, event, properties, post) {
            return;
        }
        if let Err(error) = write_atomic(&marker, b"1") {
            return debug(&error);
        }
    }
    let _ = std::fs::remove_file(home.join(INSTALL_CHANNEL));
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
        record_cli_completed("call", 1);
        assert_eq!(
            summary(&state(&home().unwrap()).counts),
            json!({
                "cli_commands": {"call": 1}, "cli_commands_total": 1, "cli_errors_total": 1,
                "computer_actions_total": 2, "tool_calls": {"click": 1, "other": 1},
                "tool_calls_total": 2, "tool_errors_total": 1,
                "transports": {"cli": 2, "daemon": 1},
            })
        );
        assert_eq!(client(Some("Claude Code")), "claude");
        assert_eq!(client(Some("a private person's client")), "other");
    }

    #[test]
    fn a_summary_is_daily_and_survives_a_lost_request() {
        let mut state = State::default();
        add(&mut state.counts, "serve_starts");
        assert_eq!(state.take_summary(1_000), None);
        let now = 1_000 + DAY;
        let unsent = state.take_summary(now).unwrap();
        // Counted while the request was in flight, then reported with it.
        add(&mut state.counts, "serve_starts");
        state.restore(unsent);
        assert_eq!(state.take_summary(now + RETRY_AFTER - 1), None);
        let retried = state.take_summary(now + RETRY_AFTER).unwrap();
        assert_eq!(summary(&retried), json!({"serve_starts": 2}));
        assert!(state.counts.is_empty());
        assert_eq!(state.take_summary(now + DAY), None);
        assert!(state.take_summary(now + RETRY_AFTER + DAY).is_some());
    }

    #[test]
    fn a_clock_that_moved_back_does_not_block_delivery() {
        let mut state = State::default();
        assert!(state.take_attempt(1_000_000));
        assert!(!state.take_attempt(1_000_001));
        assert!(state.take_attempt(500));
    }
}

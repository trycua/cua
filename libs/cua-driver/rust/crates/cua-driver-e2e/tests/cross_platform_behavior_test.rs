// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Cross-platform behavioral scenarios derived from the external CUA matrix.
//!
//! These are source-owned Rust tests, not a copy of a partner test runner. The
//! shared web fixture is loaded by Electron and Tauri on every supported OS;
//! Windows also has WebView2 coverage. The embedded-browser rows require an
//! exact CDP round trip for Electron and a structured, side-effect-free refusal
//! for hosts whose engine-to-native-window relationship cannot be proven.
//! Assertions read mutated application state from a fixture-owned loopback
//! journal, independently of the driver's accessibility snapshot. A successful
//! response alone is never sufficient.
//!
//! Run after building the shared fixtures:
//!
//! ```text
//! cargo test -p cua-driver-e2e --test cross_platform_behavior_test -- --ignored \
//!   --nocapture --test-threads=1
//! ```

#![cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]

use std::any::Any;
#[cfg(target_os = "macos")]
use std::io::Write as _;
use std::panic::{self, AssertUnwindSafe};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use cua_driver_contract::{
    ActionTarget, ClickInput, ClickPosition, GetWindowStateInput, InputDeliveryMode, ListAppsInput,
    ListWindowsInput, WindowStateOutput,
};
use cua_driver_sdk::{CuaDriver, DriverError};
use cua_driver_testkit::ax::{element_index_by_id, element_index_containing};
use cua_driver_testkit::e2e::{
    recording_evidence, shared_web_route, write_declaration_from_env, write_result_from_env,
    CaseResult, CaseSpec, Delivery, Evidence, Observation, OracleKind, RefusalCode, Scope,
    Targeting,
};
use cua_driver_testkit::observer::TargetWindow;
use cua_driver_testkit::sentinel::ForegroundSentinel;
use cua_driver_testkit::{
    harness_app, spawn_in_job, Driver, FixtureJournal, McpDriver, ToolResponse,
};

struct HostSpec {
    name: &'static str,
    path: PathBuf,
    args: Vec<&'static str>,
    title: &'static str,
}

fn host_specs() -> Vec<HostSpec> {
    let mut hosts = Vec::new();

    #[cfg(target_os = "windows")]
    {
        hosts.push(HostSpec {
            name: "electron",
            path: harness_app("harness-electron", "CuaTestHarness.Electron.exe"),
            args: vec![
                "--no-sandbox",
                "--disable-gpu",
                "--force-renderer-accessibility",
            ],
            title: "CuaTestHarness Electron",
        });
        hosts.push(HostSpec {
            name: "tauri",
            path: harness_app("harness-tauri", "CuaTestHarness.Tauri.exe"),
            args: Vec::new(),
            title: "CuaTestHarness Tauri",
        });
    }

    #[cfg(target_os = "macos")]
    {
        hosts.push(HostSpec {
            name: "electron",
            path: harness_app(
                "harness-electron",
                "CuaTestHarness.Electron.app/Contents/MacOS/Electron",
            ),
            args: vec!["--force-renderer-accessibility"],
            title: "CuaTestHarness Electron",
        });
        hosts.push(HostSpec {
            name: "tauri",
            path: harness_app(
                "harness-tauri",
                "CuaTestHarness.Tauri.app/Contents/MacOS/CuaTestHarness.Tauri",
            ),
            args: Vec::new(),
            title: "CuaTestHarness Tauri",
        });
        hosts.push(HostSpec {
            name: "wkwebview",
            path: harness_app(
                "harness-wkwebview",
                "CuaTestHarness.WKWebView.app/Contents/MacOS/CuaTestHarness.WKWebView",
            ),
            args: Vec::new(),
            title: "CuaTestHarness WKWebView",
        });
    }

    #[cfg(target_os = "linux")]
    {
        hosts.push(HostSpec {
            name: "electron",
            path: harness_app("harness-electron", "CuaTestHarness.Electron"),
            args: vec![
                "--no-sandbox",
                "--disable-gpu",
                "--force-renderer-accessibility",
            ],
            title: "CuaTestHarness Electron",
        });
        hosts.push(HostSpec {
            name: "tauri",
            path: harness_app("harness-tauri", "CuaTestHarness.Tauri"),
            args: Vec::new(),
            title: "CuaTestHarness Tauri",
        });
    }

    retain_selected_hosts(&mut hosts);
    hosts
}

/// Every harness host name `CUA_E2E_HARNESS_FILTER` may name on this platform:
/// the shared hosts from `host_specs` plus the embedded-browser-only hosts.
#[cfg(target_os = "windows")]
const KNOWN_HARNESS_HOSTS: &[&str] = &["electron", "tauri", "webview2"];
#[cfg(target_os = "macos")]
const KNOWN_HARNESS_HOSTS: &[&str] = &["electron", "tauri", "wkwebview"];
#[cfg(target_os = "linux")]
const KNOWN_HARNESS_HOSTS: &[&str] = &["electron", "tauri"];

fn retain_selected_hosts(hosts: &mut Vec<HostSpec>) {
    let filter = std::env::var("CUA_E2E_HARNESS_FILTER").ok();
    retain_hosts_named_by(hosts, filter.as_deref());
}

/// Keeps the hosts a comma-separated harness filter names; an absent or empty
/// filter keeps every host. A token that names no known host panics, so a typo
/// or a stale shard definition cannot silently shrink a certification run.
fn retain_hosts_named_by(hosts: &mut Vec<HostSpec>, filter: Option<&str>) {
    let Some(filter) = filter else {
        return;
    };
    let selected = filter
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect::<std::collections::BTreeSet<_>>();
    if selected.is_empty() {
        return;
    }
    let unknown = selected
        .iter()
        .filter(|name| !KNOWN_HARNESS_HOSTS.contains(*name))
        .copied()
        .collect::<Vec<_>>();
    assert!(
        unknown.is_empty(),
        "CUA_E2E_HARNESS_FILTER names unknown harness hosts: {} (known: {})",
        unknown.join(", "),
        KNOWN_HARNESS_HOSTS.join(", ")
    );
    hosts.retain(|host| selected.contains(host.name));
}

#[test]
fn harness_filter_keeps_named_hosts_and_rejects_unknown_names() {
    let names = |filter: Option<&str>| {
        let mut hosts = KNOWN_HARNESS_HOSTS
            .iter()
            .copied()
            .map(|name| HostSpec {
                name,
                path: PathBuf::new(),
                args: Vec::new(),
                title: "",
            })
            .collect::<Vec<_>>();
        retain_hosts_named_by(&mut hosts, filter);
        hosts.into_iter().map(|host| host.name).collect::<Vec<_>>()
    };
    assert_eq!(names(None), KNOWN_HARNESS_HOSTS);
    assert_eq!(names(Some(" , ")), KNOWN_HARNESS_HOSTS);
    assert_eq!(names(Some(" tauri ,electron")), ["electron", "tauri"]);
    for filter in ["electron,wkwebvew", "appkit", "electron,,nope"] {
        let rejected = panic::catch_unwind(|| names(Some(filter)));
        assert!(rejected.is_err(), "{filter:?} must be rejected");
    }
}

fn embedded_browser_specs() -> Vec<HostSpec> {
    let mut hosts = host_specs();
    #[cfg(target_os = "windows")]
    hosts.push(HostSpec {
        name: "webview2",
        path: harness_app("harness-webview", "CuaTestHarness.WebView.exe"),
        args: Vec::new(),
        title: "CuaTestHarness WebView",
    });
    retain_selected_hosts(&mut hosts);
    hosts
}

fn panic_message(payload: &Box<dyn Any + Send>) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| {
            payload
                .downcast_ref::<&str>()
                .map(|message| (*message).to_owned())
        })
        .unwrap_or_else(|| "test panicked without a string payload".to_owned())
}

fn run_host_case_with_outcome<F>(
    case: CaseSpec,
    spec: &HostSpec,
    test: F,
) -> Option<Box<dyn Any + Send>>
where
    F: FnOnce(&mut Fixture) -> Observation,
{
    run_cell(case, spec, &mut HostSession::default(), test)
}

#[derive(Default)]
struct HostSession {
    warm: bool,
    cached: Option<(Fixture, serde_json::Value)>,
}

impl HostSession {
    fn for_matrix() -> Self {
        Self {
            warm: std::env::var("CUA_E2E_WARM_FIXTURES").as_deref() == Ok("1")
                && std::env::var_os("WAYLAND_DISPLAY").is_none(),
            cached: None,
        }
    }

    fn acquire(
        &mut self,
        spec: &HostSpec,
        label: &str,
        evidence: &mut Evidence,
    ) -> (Fixture, Option<serde_json::Value>) {
        if let Some((mut fixture, initial)) = self.cached.take() {
            if fixture.reset_document(&initial) {
                fixture.driver.prepare_next_cell(label);
                *evidence = evidence_for_driver(&fixture.driver);
                eprintln!("[REUSE] {label} pid={} window={}", fixture.pid, fixture.wid);
                return (fixture, Some(initial));
            }
            // A missing acknowledgement, stale AX tree or uncertain focus
            // disqualifies this host for reuse. Still execute every cell.
            eprintln!(
                "[COLD] {} could not verify a clean document for {label}",
                spec.name
            );
            self.warm = false;
        }
        let fixture = launch_host_with_evidence(spec, label, evidence, self.warm);
        // Always compare against the cold launch, never a later snapshot.
        let initial = self.warm.then(|| fixture.journal.snapshot());
        (fixture, initial)
    }
}

fn run_cell<F>(
    case: CaseSpec,
    spec: &HostSpec,
    session: &mut HostSession,
    test: F,
) -> Option<Box<dyn Any + Send>>
where
    F: FnOnce(&mut Fixture) -> Observation,
{
    write_declaration_from_env(&case).expect("write E2E case declaration");
    let started = Instant::now();
    let mut evidence = Evidence::default();
    let delivery = case.delivery;
    let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
        let (mut fixture, initial) = session.acquire(spec, &case.cell_id, &mut evidence);
        let sentinel = if delivery == Delivery::Background {
            let mut sentinel = ForegroundSentinel::launch(&mut fixture.driver);
            if let Some(dir) = fixture.driver.recording_dir() {
                sentinel.persist_evidence_to(dir);
            }
            Some(sentinel)
        } else {
            None
        };
        if let Some(sentinel) = &sentinel {
            sentinel
                .assert_background_posture(TargetWindow {
                    pid: fixture.pid,
                    native_id: fixture.wid,
                })
                .expect("establish background posture before recording");
        }
        fixture.driver.start_behavior_recording();
        if let Some(sentinel) = &sentinel {
            sentinel
                .prepare_background_observation(
                    &mut fixture.driver,
                    TargetWindow {
                        pid: fixture.pid,
                        native_id: fixture.wid,
                    },
                )
                .expect("re-establish background posture after recording setup");
        }
        let mut observation = if delivery == Delivery::Background {
            let sentinel = sentinel.as_ref().expect("background sentinel");
            let (mut observation, passed) = sentinel
                .observe_background(
                    TargetWindow {
                        pid: fixture.pid,
                        native_id: fixture.wid,
                    },
                    || test(&mut fixture),
                )
                .expect("observe background desktop side effects");
            observation.passed_oracles.extend(passed);
            observation
        } else {
            test(&mut fixture)
        };
        drop(sentinel);
        if let Some(initial) = initial {
            fixture.persist_state();
            fixture.driver.finish_cell();
            session.cached = Some((fixture, initial));
        }
        observation.evidence = evidence.clone();
        observation
    }));
    match outcome {
        Ok(observation) => {
            let result = CaseResult::evaluate(case, observation, started.elapsed());
            write_result_from_env(&result).expect("write E2E case result");
            if result.test_status != cua_driver_testkit::e2e::TestStatus::Pass {
                session.cached = None;
                return Some(Box::new(result.message));
            }
            None
        }
        Err(payload) => {
            let message = panic_message(&payload);
            let result = CaseResult::evaluate(
                case,
                Observation::error(&message, evidence),
                started.elapsed(),
            );
            write_result_from_env(&result).expect("write failed E2E case result");
            Some(payload)
        }
    }
}

fn resume_first_failure(failure: Option<Box<dyn Any + Send>>) {
    if let Some(payload) = failure {
        panic::resume_unwind(payload);
    }
}

fn spawn_driver(recording_label: &str, cdp_port: Option<u16>) -> Option<McpDriver> {
    #[cfg(target_os = "macos")]
    {
        let _ = cdp_port;
        McpDriver::spawn_macos_daemon_proxy_named(recording_label)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let port = cdp_port.map(|value| value.to_string());
        match port.as_deref() {
            Some(port) => {
                McpDriver::spawn_named_with_env(recording_label, &[("CUA_DRIVER_CDP_PORT", port)])
            }
            None => McpDriver::spawn_named(recording_label),
        }
    }
}

struct Fixture {
    driver: McpDriver,
    pid: u32,
    wid: u64,
    window_x: f64,
    window_y: f64,
    name: &'static str,
    journal: FixtureJournal,
    /// The last lines a Tauri host and its WebKit processes wrote to stderr.
    stderr_tail: Option<StderrTail>,
}

type StderrTail = std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<String>>>;

/// Copy a host's stderr to the test's own and keep its last lines.
fn tee_stderr(stderr: std::process::ChildStderr) -> StderrTail {
    use std::io::{BufRead as _, Write as _};
    let tail = StderrTail::default();
    let kept = tail.clone();
    thread::spawn(move || {
        for line in std::io::BufReader::new(stderr)
            .lines()
            .map_while(Result::ok)
        {
            // Write to fd 2 itself, as the inherited stream did, not
            // through the test harness's output capture.
            let _ = writeln!(std::io::stderr(), "{line}");
            let mut kept = kept
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if kept.len() == 40 {
                kept.pop_front();
            }
            kept.push_back(line);
        }
    });
    tail
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.persist_state();
    }
}

impl Fixture {
    fn reset_document(&mut self, initial: &serde_json::Value) -> bool {
        // The foreground sentinel just exited. The OS may still be
        // transferring activation. Retry only this between-cell setup.
        let target = serde_json::json!({"pid": self.pid, "window_id": self.wid});
        if self
            .driver
            .call("bring_to_front", target.clone())
            .is_error()
        {
            thread::sleep(Duration::from_millis(250));
            let raised = self.driver.call("bring_to_front", target);
            if raised.is_error() {
                eprintln!("[RESET] could not focus fixture: {}", raised.text());
                return false;
            }
        }
        self.journal.request_new_document();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if self.journal.matches_focused_document(initial) {
                let state = window_state(self);
                if !state.is_error()
                    && state.tree_text().contains("WEB_HARNESS_MARKER_v1")
                    && self.journal.matches_focused_document(initial)
                {
                    assert_laid_out(self);
                    return true;
                }
            }
            thread::sleep(Duration::from_millis(40));
        }
        eprintln!(
            "[RESET] timed out verifying fixture (state matches: {}, focused and clean: {})",
            self.journal.snapshot() == *initial,
            self.journal.matches_focused_document(initial)
        );
        false
    }

    fn persist_state(&self) {
        if let Some(dir) = self.driver.recording_dir() {
            std::fs::write(
                dir.join("fixture-state.json"),
                serde_json::to_vec_pretty(&self.journal.snapshot())
                    .expect("serialize fixture state"),
            )
            .expect("persist fixture state");
        }
    }
}

fn evidence_for_driver(driver: &McpDriver) -> Evidence {
    recording_evidence(driver.recording_dir())
}

fn allocate_loopback_port() -> u16 {
    let listener =
        std::net::TcpListener::bind(("127.0.0.1", 0)).expect("allocate an ephemeral fixture port");
    listener.local_addr().expect("read fixture port").port()
}

fn accessibility_readiness_timeout(host_name: &str) -> Duration {
    if matches!(host_name, "electron" | "tauri") {
        Duration::from_secs(30)
    } else {
        Duration::from_secs(10)
    }
}

fn launch_host_with_evidence(
    spec: &HostSpec,
    scenario: &str,
    evidence: &mut Evidence,
    reusable: bool,
) -> Fixture {
    if !spec.path.exists() {
        panic!(
            "{} fixture is required but was not staged at {:?}",
            spec.name, spec.path
        );
    }

    let recording_label = scenario.to_owned();
    let cdp_port = matches!(spec.name, "electron" | "webview2").then(allocate_loopback_port);
    let mut driver = spawn_driver(&recording_label, cdp_port).unwrap_or_else(|| {
        panic!(
            "cua-driver could not be started for the required {} fixture",
            spec.name
        )
    });
    *evidence = evidence_for_driver(&driver);
    let journal = FixtureJournal::start();
    let mut command = Command::new(&spec.path);
    command
        .args(&spec.args)
        .env(
            "CUA_E2E_FIXTURE_JOURNAL_URL",
            if reusable {
                format!("{}?reuse", journal.url())
            } else {
                journal.url().to_owned()
            },
        )
        .stdout(Stdio::inherit())
        .stderr(if spec.name == "tauri" {
            Stdio::piped()
        } else {
            Stdio::inherit()
        });
    match spec.name {
        "electron" => {
            command.env(
                "CUA_ELECTRON_CDP_PORT",
                cdp_port.expect("Electron CDP port").to_string(),
            );
        }
        "webview2" => {
            command.env(
                "CUA_WEBVIEW_CDP_PORT",
                cdp_port.expect("WebView2 CDP port").to_string(),
            );
        }
        _ => {}
    }
    let before_windows = driver
        .call("list_windows", serde_json::json!({}))
        .structured()["windows"]
        .as_array()
        .map(|windows| {
            windows
                .iter()
                .filter_map(|window| window["window_id"].as_u64())
                .collect::<std::collections::HashSet<_>>()
        })
        .unwrap_or_default();
    let mut child = spawn_in_job(&mut command)
        .unwrap_or_else(|error| panic!("failed to launch {} fixture: {error}", spec.name));
    let stderr_tail = child.stderr.take().map(tee_stderr);
    let pid = child.id();
    driver.reaper().push(child);

    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        let windows = driver.call("list_windows", serde_json::json!({}));
        if let Some(items) = windows.structured()["windows"].as_array() {
            if let Some(window) = items.iter().find(|window| {
                window["window_id"]
                    .as_u64()
                    .map(|id| !before_windows.contains(&id))
                    .unwrap_or(false)
                    && window["title"].as_str().unwrap_or("").contains(spec.title)
            }) {
                if let Some(wid) = window["window_id"].as_u64() {
                    let actual_pid = window["pid"].as_u64().unwrap_or(pid as u64) as u32;
                    let bounds = &window["bounds"];
                    driver.reaper().track_pid(actual_pid);
                    let mut fixture = Fixture {
                        driver,
                        pid: actual_pid,
                        wid,
                        window_x: bounds["x"].as_f64().unwrap_or(0.0),
                        window_y: bounds["y"].as_f64().unwrap_or(0.0),
                        name: spec.name,
                        journal,
                        stderr_tail,
                    };
                    // Electron and Tauri can need more than the generic fixture
                    // budget to start their renderer and expose the remote
                    // accessibility subtree on a cold host.
                    let ax_timeout = accessibility_readiness_timeout(spec.name);
                    let ax_deadline = Instant::now() + ax_timeout;
                    let mut last_tree = String::new();
                    while Instant::now() < ax_deadline {
                        let state = window_state(&mut fixture);
                        last_tree.clear();
                        last_tree.push_str(state.tree_text());
                        if last_tree.contains("WEB_HARNESS_MARKER_v1")
                            && fixture.journal.contains("WEB_HARNESS_MARKER_v1")
                        {
                            assert_laid_out(&fixture);
                            eprintln!("READY {scenario}: daemon usable, fixture pid={actual_pid} window_id={wid}, AX and journal marker present");
                            return fixture;
                        }
                        thread::sleep(Duration::from_millis(250));
                    }
                    panic!(
                        "{} fixture accessibility tree did not become ready; last tree:\n{}",
                        spec.name, last_tree
                    );
                }
            }
        }
        thread::sleep(Duration::from_millis(250));
    }
    panic!("{} fixture window did not appear", spec.name);
}

fn window_state(fixture: &mut Fixture) -> ToolResponse {
    let state = fixture.driver.call(
        "get_window_state",
        serde_json::json!({
            "pid": fixture.pid as i64,
            "window_id": fixture.wid,

            "timeout_ms": 10_000
        }),
    );
    refresh_wayland_window_geometry(fixture);
    state
}

/// A ready fixture's accessibility tree. A walk cut short at its deadline
/// lacks elements a row then reads as missing, so it gets room on a slow
/// runner and fails as truncated if that is not enough.
fn snapshot(fixture: &mut Fixture) -> ToolResponse {
    let state = window_state(fixture);
    let structured = state.structured();
    assert!(
        structured["truncated"].as_bool() != Some(true),
        "the accessibility walk of window {} was truncated ({}), so its tree is incomplete",
        fixture.wid,
        structured["truncation_reason"]
            .as_str()
            .unwrap_or("no reason given")
    );
    state
}

/// A web fixture page laid out collapsed (seen with WebKitGTK on a runner
/// without a DRM render node) stacks its controls, so pointer rows would
/// fail as misdelivered. Report the host's renderer instead, with what the
/// page and the host process reported about it.
fn assert_laid_out(fixture: &Fixture) {
    let scroll = &fixture.journal.snapshot()["scroll-tall"];
    if scroll["clientHeight"].as_u64() != Some(0) {
        return;
    }
    let renderer_env: Vec<String> = std::env::vars()
        .filter(|(name, _)| name.starts_with("WEBKIT_") || name.starts_with("GDK_"))
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    let stderr_tail = fixture.stderr_tail.as_ref().map_or_else(
        || "not captured".to_owned(),
        |tail| {
            let tail = tail
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            tail.iter().cloned().collect::<Vec<_>>().join("\n")
        },
    );
    panic!(
        "environment: the {} fixture page laid out collapsed (#scroll-tall clientHeight 0), \
         so its controls are not where its accessibility tree places them; this host's web \
         renderer is broken, and no row on this fixture can be judged\n\
         page layout: {}\nhost env: {}\nhost stderr tail:\n{stderr_tail}",
        fixture.name,
        scroll["layout"],
        renderer_env.join(" "),
    );
}

#[cfg(target_os = "linux")]
fn refresh_wayland_window_geometry(fixture: &mut Fixture) {
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return;
    }
    // A compositor may place a newly mapped toplevel after its first
    // list_windows appearance. Re-read the current compositor-owned geometry
    // for every snapshot, matching the native GTK harness, instead of turning
    // that launch-time placement into a stale PX coordinate origin.
    let windows = fixture.driver.call(
        "list_windows",
        serde_json::json!({ "pid": fixture.pid as i64 }),
    );
    let Some(window) = windows.structured()["windows"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|window| window["pid"].as_u64() == Some(fixture.pid as u64))
        })
    else {
        return;
    };
    if let Some(window_id) = window["window_id"].as_u64() {
        fixture.wid = window_id;
    }
    let bounds = &window["bounds"];
    fixture.window_x = bounds["x"].as_f64().unwrap_or(fixture.window_x);
    fixture.window_y = bounds["y"].as_f64().unwrap_or(fixture.window_y);
}

#[cfg(not(target_os = "linux"))]
fn refresh_wayland_window_geometry(_fixture: &mut Fixture) {}

fn window_origin(fixture: &Fixture, _state: &ToolResponse) -> (f64, f64) {
    #[cfg(target_os = "macos")]
    {
        // macOS list_windows can report zero bounds for a daemon-proxied app;
        // the AX window frame remains the authoritative screen origin.
        if let Some(frame) = _state.structured()["elements"]
            .as_array()
            .and_then(|elements| {
                elements
                    .iter()
                    .find(|element| element["role"].as_str() == Some("AXWindow"))
            })
            .and_then(|window| window["frame"].as_object())
        {
            return (
                frame["x"].as_f64().unwrap_or(0.0),
                frame["y"].as_f64().unwrap_or(0.0),
            );
        }
    }
    (fixture.window_x, fixture.window_y)
}

fn screenshot_scale(state: &ToolResponse) -> (f64, f64) {
    screenshot_scale_for_platform(state.structured(), cfg!(target_os = "linux"))
}

fn screenshot_scale_for_platform(state: &serde_json::Value, linux: bool) -> (f64, f64) {
    if linux {
        // The AT-SPI frame can include a client-side shadow that the window
        // capture leaves out, so its size says nothing about a resize. The
        // driver publishes frame_scale exactly when it shrank the capture.
        let scale = state["frame_scale"].as_f64().unwrap_or(1.0);
        assert!(
            scale.is_finite() && scale > 0.0,
            "invalid frame_scale: {scale}"
        );
        return (scale, scale);
    }
    let capture = (
        state["screenshot_width"].as_f64().unwrap_or(0.0),
        state["screenshot_height"].as_f64().unwrap_or(0.0),
    );
    let window = state["elements"]
        .as_array()
        .and_then(|elements| {
            elements
                .iter()
                .find(|element| element["role"].as_str() == Some("AXWindow"))
        })
        .map(|window| {
            (
                window["frame"]["w"].as_f64().unwrap_or(0.0),
                window["frame"]["h"].as_f64().unwrap_or(0.0),
            )
        })
        .unwrap_or((0.0, 0.0));
    if capture.0 > 0.0 && capture.1 > 0.0 && window.0 > 0.0 && window.1 > 0.0 {
        (capture.0 / window.0, capture.1 / window.1)
    } else {
        (1.0, 1.0)
    }
}

fn screenshot_local_point(
    screen_point: (f64, f64),
    window_origin: (f64, f64),
    scale: (f64, f64),
) -> (f64, f64) {
    (
        (screen_point.0 - window_origin.0) * scale.0,
        (screen_point.1 - window_origin.1) * scale.1,
    )
}

#[test]
fn linux_frame_scale_drives_resized_screenshot_scale() {
    let state = serde_json::json!({
        "screenshot_width": 1568,
        "screenshot_height": 852,
        "frame_scale": 0.8,
        "elements": [{
            "element_index": 0,
            "role": "frame",
            "frame": {"x": 12, "y": 38, "w": 1896, "h": 1030}
        }, {
            "element_index": 1,
            "role": "AXWindow",
            "frame": {"x": 0, "y": 0, "w": 1000, "h": 500}
        }]
    });

    assert_eq!(screenshot_scale_for_platform(&state, true), (0.8, 0.8));

    let ax_scale = screenshot_scale_for_platform(&state, false);
    assert!((ax_scale.0 - 1568.0 / 1000.0).abs() < f64::EPSILON);
    assert!((ax_scale.1 - 852.0 / 500.0).abs() < f64::EPSILON);
}

#[test]
fn linux_decorated_frame_is_not_a_screenshot_resize() {
    // A cua-compositor window capture is the 896x736 window without its
    // client-side shadow, while AT-SPI reports the 940x780 shadowed frame.
    // The driver did not resize the capture, so it publishes no frame_scale.
    let state = serde_json::json!({
        "screenshot_width": 896,
        "screenshot_height": 736,
        "elements": [{
            "element_index": 0,
            "role": "frame",
            "frame": {"x": 0, "y": 0, "w": 940, "h": 780}
        }]
    });

    let scale = screenshot_scale_for_platform(&state, true);
    assert_eq!(scale, (1.0, 1.0));
    // The "Open child window" button centre stays on the button.
    let point = screenshot_local_point((672.5, 363.5), (0.0, 0.0), scale);
    assert_eq!(point, (672.5, 363.5));
}

#[test]
fn resized_screenshot_coordinates_use_capture_scale() {
    let state = serde_json::json!({
        "screenshot_width": 1568,
        "screenshot_height": 852,
        "frame_scale": 0.8,
        "elements": [{
            "role": "frame",
            "frame": {"x": 12, "y": 38, "w": 1896, "h": 1030}
        }]
    });
    let scale = screenshot_scale_for_platform(&state, true);
    let point = screenshot_local_point((949.0, 398.0), (12.0, 38.0), scale);

    // (949 - 12) * 0.8 and (398 - 38) * 0.8.
    assert!((point.0 - 749.6).abs() < 0.001);
    assert!((point.1 - 288.0).abs() < 0.001);
    assert!(point.0 < 1568.0);
    assert!(point.1 < 852.0);
}

fn require_element(snapshot: &ToolResponse, id: &str) -> u64 {
    // Some WebKit/Chromium AX adapters preserve the DOM id as an annotation
    // instead of emitting the common `id=...` form. Searching the visible
    // label fallback handles adapters that omit both forms.
    let visible_label = match id {
        "editor-document" | "editor-save" | "scroll-tall" => id,
        "border-click-target" => "Click target (left / right / double)",
        "txt-input" => "type here",
        "keyboard-input" => "keyboard-input",
        "drag-source" => "Drag source",
        "drop-target" => "Drop target",
        "btn-open-child-window" => "Open child window",
        _ => id,
    };
    let platform_id = match id {
        // Chromium exposes the DOM id through AX, while data-cua-id is the
        // canonical identifier shared with the native harnesses.
        "border-click-target" => "click-target",
        _ => id,
    };
    element_index_by_id(snapshot.tree_text(), id)
        .or_else(|| element_index_by_id(snapshot.tree_text(), platform_id))
        .or_else(|| element_index_containing(snapshot.tree_text(), id))
        .or_else(|| element_index_containing(snapshot.tree_text(), visible_label))
        .unwrap_or_else(|| {
            panic!(
                "{}: missing AX element {id:?}: {}",
                "shared-web",
                snapshot.tree_text()
            )
        })
}

fn element_center(snapshot: &ToolResponse, element_index: u64) -> (f64, f64) {
    element_frame_center(snapshot, element_index)
        .unwrap_or_else(|| panic!("element [{element_index}] has no frame"))
}

fn element_frame_center(snapshot: &ToolResponse, element_index: u64) -> Option<(f64, f64)> {
    let frame = snapshot.structured()["elements"]
        .as_array()
        .and_then(|elements| {
            elements
                .iter()
                .find(|element| element["element_index"].as_u64() == Some(element_index))
        })
        .and_then(|element| element["frame"].as_object())?;
    Some((
        frame["x"].as_f64().unwrap_or(0.0) + frame["w"].as_f64().unwrap_or(0.0) / 2.0,
        frame["y"].as_f64().unwrap_or(0.0) + frame["h"].as_f64().unwrap_or(0.0) / 2.0,
    ))
}

/// Native Wayland background pixel rows are typed refusals. A compositor may
/// withhold the per-window crop size or the element frames for a window it
/// hides (niri hides a floating window behind a fullscreen one and reports no
/// geometry for it), so these rows aim at inert coordinates and let the
/// driver publish its refusal without an unverifiable screenshot oracle.
fn wayland_background_px_row(delivery: &str) -> bool {
    delivery == "background"
        && cua_driver_testkit::e2e::DisplayServer::current()
            == cua_driver_testkit::e2e::DisplayServer::Wayland
}

fn assert_fixture_contains(fixture: &Fixture, marker: &str) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if fixture.journal.contains(marker) {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "{}: fixture journal did not reach {marker:?}: {}",
                fixture.name,
                fixture.journal.snapshot()
            );
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn assert_fixture_value(fixture: &Fixture, id: &str, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let state = fixture.journal.snapshot();
        if state[id]["value"].as_str() == Some(expected) {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "{}: fixture value {id:?} did not reach {expected:?}: {state}",
                fixture.name
            );
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn assert_fixture_single_insertion(
    fixture: &Fixture,
    id: &str,
    initial: &str,
    inserted: &str,
) -> String {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let state = fixture.journal.snapshot();
        if let Some(value) = state[id]["value"].as_str() {
            if value.len() == initial.len() + inserted.len() {
                for (offset, _) in value.match_indices(inserted) {
                    let mut without_insertion = value.to_owned();
                    without_insertion.replace_range(offset..offset + inserted.len(), "");
                    if without_insertion == initial {
                        return value.to_owned();
                    }
                }
            }
        }
        if Instant::now() >= deadline {
            panic!(
                "{}: fixture value {id:?} did not insert {inserted:?} exactly once into {initial:?}: {state}",
                fixture.name
            );
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn assert_fixture_text(fixture: &Fixture, id: &str, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let state = fixture.journal.snapshot();
        if state[id]["text"].as_str() == Some(expected) {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "{}: fixture text {id:?} did not reach {expected:?}: {state}",
                fixture.name
            );
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn fixture_scroll_reached_viewport(state: &serde_json::Value) -> bool {
    let scroll = &state["scroll-tall"];
    let (Some(offset), Some(page)) = (
        scroll["scrollTop"].as_f64(),
        scroll["clientHeight"].as_f64(),
    ) else {
        return false;
    };
    offset.is_finite() && page.is_finite() && page > 0.0 && offset >= page
}

#[test]
fn scroll_oracle_reads_live_geometry_not_event_mirrors() {
    use serde_json::json;
    let mut state = json!({
        "scroll-tall": {"scrollTop": 208, "clientHeight": 128},
        "lbl-scroll-offset": {"text": "scroll_offset=104"},
        "lbl-scroll-client-height": {"text": "scroll_client_height=128"}
    });
    assert!(fixture_scroll_reached_viewport(&state));
    state["scroll-tall"]["scrollTop"] = json!(128.25);
    assert!(fixture_scroll_reached_viewport(&state));
    state["lbl-scroll-offset"]["text"] = json!("scroll_offset=256");
    for offset in [0.0, 104.0, 127.99] {
        state["scroll-tall"]["scrollTop"] = json!(offset);
        assert!(!fixture_scroll_reached_viewport(&state));
    }
}

#[test]
fn scroll_oracle_rejects_missing_or_invalid_geometry() {
    use serde_json::{json, Value};
    for invalid in [Value::Null, json!("128"), json!(true), json!({}), json!([])] {
        assert!(!fixture_scroll_reached_viewport(&json!({
            "scroll-tall": {"scrollTop": invalid.clone(), "clientHeight": 128}
        })));
        assert!(!fixture_scroll_reached_viewport(&json!({
            "scroll-tall": {"scrollTop": 256, "clientHeight": invalid}
        })));
    }
    for height in [0, -1] {
        assert!(!fixture_scroll_reached_viewport(&json!({
            "scroll-tall": {"scrollTop": 256, "clientHeight": height}
        })));
    }
    for absent in [
        json!({}),
        json!({"scroll-tall": {}}),
        json!({"scroll-tall": {"scrollTop": 256}}),
        json!({"scroll-tall": {"clientHeight": 128}}),
    ] {
        assert!(!fixture_scroll_reached_viewport(&absent));
    }
}

// Exercise text-only MCP clients even though the testkit requests full_output.
fn text_snapshot_id(state: &ToolResponse) -> String {
    let text = state.raw["result"]["content"]
        .as_array()
        .expect("MCP content blocks")
        .iter()
        .find_map(|block| block.get("text")?.as_str())
        .unwrap();
    let handle = text
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .find_map(|field| field.strip_prefix("snapshot_id="))
        .expect("snapshot_id in text header");
    assert_eq!(handle, state.snapshot_id());
    handle.to_owned()
}

fn action_target_args(
    fixture: &Fixture,
    state: &ToolResponse,
    id: &str,
    addressing: &str,
    delivery: &str,
) -> serde_json::Value {
    let index = require_element(state, id);
    let mut args = serde_json::json!({
        "pid": fixture.pid as i64,
        "window_id": fixture.wid,
        "delivery_mode": delivery,
    });
    let object = args.as_object_mut().expect("action arguments object");
    if addressing == "ax" {
        object.insert(
            "element_token".to_owned(),
            serde_json::json!(format!("{}:{index}", text_snapshot_id(state))),
        );
    } else {
        let origin = window_origin(fixture, state);
        let scale = screenshot_scale(state);
        let width = state.structured()["screenshot_width"].as_f64();
        let height = state.structured()["screenshot_height"].as_f64();
        let frame_center = element_frame_center(state, index);
        let (Some(width), Some(height), Some(screen_point)) = (width, height, frame_center) else {
            if wayland_background_px_row(delivery) {
                object.insert("x".to_owned(), serde_json::json!(0.0));
                object.insert("y".to_owned(), serde_json::json!(0.0));
                return args;
            }
            if frame_center.is_none() {
                panic!("element [{index}] has no frame");
            }
            panic!("PX action requires screenshot dimensions for {delivery} delivery");
        };
        let (local_x, local_y) = screenshot_local_point(screen_point, origin, scale);
        eprintln!(
            "[shared-px] {} target={id} screen=({:.1},{:.1}) origin=({:.1},{:.1}) scale=({:.3},{:.3}) local=({local_x:.1},{local_y:.1}) capture=({width:.1}x{height:.1})",
            fixture.name, screen_point.0, screen_point.1, origin.0, origin.1, scale.0, scale.1
        );
        assert!(
            local_x >= 0.0 && local_x < width && local_y >= 0.0 && local_y < height,
            "{}: PX target {id:?} center ({local_x:.1}, {local_y:.1}) is outside the captured window ({width:.1}x{height:.1}); fix the harness layout",
            fixture.name
        );
        object.insert("x".to_owned(), serde_json::json!(local_x));
        object.insert("y".to_owned(), serde_json::json!(local_y));
    }
    args
}

fn run_pointer_action(
    fixture: &mut Fixture,
    action: &str,
    addressing: &str,
    delivery: &str,
    expected_marker: &str,
) -> Observation {
    let pre = snapshot(fixture);
    let journal_before = fixture.journal.snapshot();
    let mut args = action_target_args(fixture, &pre, "border-click-target", addressing, delivery);
    match action {
        "right_click" => args["button"] = serde_json::json!("right"),
        "double_click" => args["count"] = serde_json::json!(2),
        "left_click" => {}
        _ => unreachable!(),
    }
    let response = fixture.driver.call("click", args);
    if let Some(code) = background_refusal_code(&response, delivery) {
        return refused_without_fixture_mutation(fixture, &journal_before, code, &response);
    }
    if delivery == "foreground" && addressing == "ax" && kwin_gates_element_gesture(action) {
        assert!(
            response.is_error()
                && response.structured()["code"] == "foreground_unavailable"
                && response.structured()["effect"] == "refused",
            "{}: {action} by element did not refuse exactly: {}",
            fixture.name,
            response.raw
        );
        let code = RefusalCode::ForegroundUnavailable;
        return refused_without_fixture_mutation(fixture, &journal_before, code, &response);
    }
    assert!(
        !response.is_error(),
        "{}: {action} {addressing}/{delivery} failed: {}",
        fixture.name,
        response.text()
    );
    assert_fixture_contains(fixture, expected_marker);
    if action == "left_click" {
        assert_native_hyprland_semantic_route(
            fixture,
            "left_click",
            addressing,
            delivery,
            &response,
        );
    }
    delivered_observation()
}

/// Whether KWin leaves this gesture on an element without a route. AT-SPI has no
/// such action, and KWin's input gate takes only a point the caller verified,
/// not one the driver derives from the element's frame.
fn kwin_gates_element_gesture(action: &str) -> bool {
    matches!(action, "right_click" | "double_click") && cua_driver_testkit::e2e::kwin_session()
}

fn delivered_observation() -> Observation {
    Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
}

fn sdk_window_input(fixture: &Fixture) -> GetWindowStateInput {
    GetWindowStateInput {
        pid: fixture.pid,
        window_id: fixture.wid,
        session: None,
        query: None,
        include_accessibility_tree: Some(true),
        include_screenshot: Some(false),
        screenshot_out_file: None,
        max_elements: None,
        // The first walk after launch can meet a cold Chromium accessibility
        // tree. The 1 s default then returns a partial tree without the click
        // target on slow hosts (#4149), so use the documented retry budget.
        timeout_ms: Some(5000),
        max_depth: None,
        max_image_dimension: None,
        tree_format: None,
        since: None,
        verbose: None,
        full_output: None,
    }
}

fn sdk_click_token(state: &WindowStateOutput) -> String {
    let elements = state.elements.as_ref().expect("typed AX elements");
    // The fixture's aria-label is its accessible name. Native adapters need
    // not preserve the DOM id or visible text in the rendered markdown.
    [
        "border-click-target",
        "Click target (left / right / double)",
    ]
    .into_iter()
    .find_map(|label| {
        elements
            .iter()
            .find(|element| element.label.as_deref() == Some(label))
            .and_then(|element| element.element_token.clone())
    })
    .unwrap_or_else(|| {
        panic!(
            "typed click target has no snapshot-bound token (truncated={:?}, \
             truncation_reason={:?}, elements_complete={:?}): {elements:?}",
            state.truncated, state.truncation_reason, state.elements_complete
        )
    })
}

#[test]
fn typed_click_target_uses_accessible_label_without_markdown_ids() {
    for label in [
        "border-click-target",
        "Click target (left / right / double)",
    ] {
        let state: WindowStateOutput = serde_json::from_value(serde_json::json!({
            "pid": 42,
            "window_id": 73,
            "tree_markdown": "[9] button \"border-click-target\"",
            "elements": [{
                "element_index": 9,
                "role": "button",
                "depth": 1,
                "label": label,
                "element_token": "snapshot-token"
            }]
        }))
        .unwrap();
        assert_eq!(sdk_click_token(&state), "snapshot-token");
    }
}

fn sdk_background_click(fixture: &Fixture, token: String) -> ClickInput {
    ClickInput {
        target: ActionTarget::Window {
            pid: fixture.pid,
            window_id: fixture.wid,
        },
        position: ClickPosition::Element {
            element_token: token,
        },
        delivery_mode: InputDeliveryMode::Background,
        session: None,
        button: None,
        count: None,
    }
}

fn run_typed_sdk_native_window(fixture: &mut Fixture) -> Observation {
    let runtime = tokio::runtime::Runtime::new().expect("SDK test runtime");
    // The macOS harness authorizes the installed daemon, not cargo's test
    // executable. Exercise the typed SDK over that verified native backend.
    #[cfg(target_os = "macos")]
    let sdk = {
        let socket = std::env::var("CUA_E2E_MACOS_DAEMON_SOCKET")
            .expect("canonical macOS harness must specify its authorized daemon socket");
        CuaDriver::connect(Some(socket)).expect("connect SDK to authorized macOS daemon")
    };
    // KWin grants its interfaces to the registered driver only, and a window
    // handle there belongs to the process that listed the window, so the SDK
    // talks to the daemon that listed the fixture's.
    #[cfg(not(target_os = "macos"))]
    let sdk = if cua_driver_testkit::e2e::kwin_session() {
        CuaDriver::connect(Some(fixture.driver.socket().to_owned()))
            .expect("connect SDK to the fixture's KWin daemon")
    } else {
        use cua_driver_sdk::{
            ConfiguredDriverOptions, RuntimeAuthorizationOptions, SessionPermissionMode,
        };

        // Match the disposable desktop opt-in that McpDriver applies only to
        // its child process, without changing this test process's environment.
        if std::env::var_os("CUA_E2E_UNRESTRICTED_GUI").is_some() {
            CuaDriver::create_configured(ConfiguredDriverOptions {
                authorization: RuntimeAuthorizationOptions {
                    allowed_modes: vec![SessionPermissionMode::Unrestricted],
                    compatibility_mode: SessionPermissionMode::Unrestricted,
                    compatibility_capability_manifest_path: None,
                    unrestricted_acknowledged: true,
                    max_session_ttl_seconds: 300,
                    max_idle_ttl_seconds: 300,
                },
            })
        } else {
            CuaDriver::create(None)
        }
        .expect("create in-process native SDK runtime")
    };

    runtime.block_on(async {
        let apps = sdk
            .list_apps(ListAppsInput {})
            .await
            .expect("typed app discovery");
        assert!(
            apps.apps
                .iter()
                .any(|app| app.pid == fixture.pid && app.running),
            "typed app discovery must include the running fixture"
        );
        let windows = sdk
            .list_windows(ListWindowsInput {
                pid: None,
                on_screen_only: None,
            })
            .await
            .expect("typed window discovery");
        assert!(
            windows
                .windows
                .iter()
                .any(|window| window.window_id == fixture.wid && window.pid == Some(fixture.pid)),
            "typed window discovery must preserve exact fixture identity"
        );

        let before = sdk
            .get_window_state(sdk_window_input(fixture))
            .await
            .expect("typed initial window state");
        assert_eq!((before.pid, before.window_id), (fixture.pid, fixture.wid));
        let stale_token = sdk_click_token(&before);
        let current = sdk
            .get_window_state(sdk_window_input(fixture))
            .await
            .expect("typed fresh window state invalidates previous token");
        let current_token = sdk_click_token(&current);
        assert_ne!(
            stale_token, current_token,
            "fresh snapshot must mint fresh tokens"
        );
        let journal_before = fixture.journal.snapshot();
        let stale = sdk
            .click(sdk_background_click(fixture, stale_token))
            .await
            .expect_err("stale SDK token must refuse");
        assert!(
            matches!(stale, DriverError::Tool { ref tool, ref error_code, .. }
            if tool == "click" && error_code == "stale_element_token"),
            "expected typed stale-token refusal, got {stale:?}"
        );
        thread::sleep(Duration::from_millis(150));
        assert_eq!(
            fixture.journal.snapshot(),
            journal_before,
            "stale SDK token changed fixture state"
        );

        let other_window = windows
            .windows
            .iter()
            .find(|window| window.window_id != fixture.wid && window.pid != Some(fixture.pid))
            .expect("foreground sentinel supplies a different native window");
        let mut mismatched = sdk_background_click(fixture, current_token.clone());
        mismatched.target = ActionTarget::Window {
            pid: fixture.pid,
            window_id: other_window.window_id,
        };
        let mismatch = sdk
            .click(mismatched)
            .await
            .expect_err("SDK token must not address a different window");
        assert!(
            matches!(mismatch, DriverError::Tool { ref tool, ref error_code, .. }
            if tool == "click" && matches!(error_code.as_str(),
                "conflicting_element_target" | "window_not_found" | "window_pid_mismatch")),
            "expected typed window-identity refusal, got {mismatch:?}"
        );
        thread::sleep(Duration::from_millis(150));
        assert_eq!(
            fixture.journal.snapshot(),
            journal_before,
            "mismatched SDK window identity changed fixture state"
        );

        sdk.click(sdk_background_click(fixture, current_token.clone()))
            .await
            .expect("typed background element click");
        assert_fixture_contains(fixture, "last_action=left_click");
        // Match the fixture's delivery contract: its DOM journal is the effect
        // oracle because embedded browsers can retain stale accessible text.
        // A fresh native observation must still preserve identity and tokens.
        let after = sdk
            .get_window_state(sdk_window_input(fixture))
            .await
            .expect("typed post-action window state");
        assert_eq!((after.pid, after.window_id), (fixture.pid, fixture.wid));
        assert_ne!(
            sdk_click_token(&after),
            current_token,
            "post-action observation must mint a fresh snapshot-bound token"
        );
        sdk.shutdown().await.expect("shut down typed SDK client");
    });
    delivered_observation()
}

fn refused_without_fixture_mutation(
    fixture: &Fixture,
    before: &serde_json::Value,
    code: RefusalCode,
    response: &ToolResponse,
) -> Observation {
    thread::sleep(Duration::from_millis(150));
    let after = fixture.journal.snapshot();
    assert_eq!(
        &after, before,
        "{}: refused action mutated fixture state: before={before}, after={after}",
        fixture.name
    );
    Observation::refused(
        code,
        vec![OracleKind::FixtureState],
        response.text(),
        Evidence::default(),
    )
}

fn unverified_background_protocol_oracle(
    response: &ToolResponse,
    delivery: &str,
) -> Vec<OracleKind> {
    if !cfg!(target_os = "windows") || delivery != "background" {
        return Vec::new();
    }
    assert_eq!(
        response.action_effect(),
        Some("unverifiable"),
        "background dispatch without independent read-back must remain unverifiable: {}",
        response.text()
    );
    vec![OracleKind::Protocol]
}

fn background_refusal_code(response: &ToolResponse, delivery: &str) -> Option<RefusalCode> {
    if delivery != "background" || !response.is_error() {
        return None;
    }
    response.structured()["code"]
        .as_str()
        .and_then(RefusalCode::from_driver_code)
}

fn run_text_action(fixture: &mut Fixture, addressing: &str, delivery: &str) -> Observation {
    let pre = snapshot(fixture);
    let journal_before = fixture.journal.snapshot();
    let text = format!("cua-{addressing}-{delivery}");
    let mut args = action_target_args(fixture, &pre, "txt-input", addressing, delivery);
    args.as_object_mut()
        .expect("type_text arguments object")
        .insert("text".to_owned(), serde_json::json!(text));
    let response = fixture.driver.call("type_text", args);
    if let Some(code) = background_refusal_code(&response, delivery) {
        return refused_without_fixture_mutation(fixture, &journal_before, code, &response);
    }
    assert!(
        !response.is_error(),
        "{}: type_text {addressing}/{delivery} failed: {}",
        fixture.name,
        response.text()
    );
    let mut passed = vec![OracleKind::FixtureState];
    if addressing == "px" {
        passed.extend(unverified_background_protocol_oracle(&response, delivery));
    }
    thread::sleep(Duration::from_millis(250));
    assert_fixture_contains(fixture, &format!("mirror={text}"));
    assert_fixture_value(fixture, "number-input", "42");
    Observation::delivered(passed, Evidence::default())
}

fn run_type_submit_action(fixture: &mut Fixture, addressing: &str, delivery: &str) -> Observation {
    let pre = snapshot(fixture);
    let journal_before = fixture.journal.snapshot();
    let text = format!("cua-submit-{addressing}-{delivery}");
    let mut type_args = action_target_args(fixture, &pre, "keyboard-input", addressing, delivery);
    type_args
        .as_object_mut()
        .expect("type-submit type_text arguments object")
        .insert("text".to_owned(), serde_json::json!(text));
    let type_response = fixture.driver.call("type_text", type_args);
    if let Some(code) = background_refusal_code(&type_response, delivery) {
        return refused_without_fixture_mutation(fixture, &journal_before, code, &type_response);
    }
    assert!(
        !type_response.is_error(),
        "{}: type-submit type_text {addressing}/{delivery} failed: {}",
        fixture.name,
        type_response.text()
    );
    assert_fixture_value(fixture, "keyboard-input", &text);
    assert_fixture_value(fixture, "number-input", "42");

    let post_type = snapshot(fixture);
    let mut enter_args =
        action_target_args(fixture, &post_type, "keyboard-input", addressing, delivery);
    enter_args
        .as_object_mut()
        .expect("type-submit press_key arguments object")
        .insert("key".to_owned(), serde_json::json!("return"));
    let enter_response = fixture.driver.call("press_key", enter_args);
    if let Some(code) = background_refusal_code(&enter_response, delivery) {
        return refused_without_fixture_mutation(fixture, &journal_before, code, &enter_response);
    }
    assert!(
        !enter_response.is_error(),
        "{}: type-submit Enter {addressing}/{delivery} failed: {}",
        fixture.name,
        enter_response.text()
    );
    assert_fixture_contains(fixture, &format!("key_state=submitted:{text}"));
    assert_fixture_value(fixture, "number-input", "42");

    let mut passed = vec![OracleKind::FixtureState];
    if addressing == "px" {
        passed.extend(unverified_background_protocol_oracle(
            &type_response,
            delivery,
        ));
    }
    passed.extend(unverified_background_protocol_oracle(
        &enter_response,
        delivery,
    ));
    Observation::delivered(passed, Evidence::default())
}

fn run_press_key_action(fixture: &mut Fixture, addressing: &str, delivery: &str) -> Observation {
    let pre = snapshot(fixture);
    let journal_before = fixture.journal.snapshot();
    let mut press_args = action_target_args(fixture, &pre, "keyboard-input", addressing, delivery);
    press_args
        .as_object_mut()
        .expect("press_key arguments object")
        .insert("key".to_owned(), serde_json::json!("return"));
    let response = fixture.driver.call("press_key", press_args);
    if let Some(code) = background_refusal_code(&response, delivery) {
        return refused_without_fixture_mutation(fixture, &journal_before, code, &response);
    }
    assert!(
        !response.is_error(),
        "{}: press_key {addressing}/{delivery} failed: {}",
        fixture.name,
        response.text()
    );
    let mut passed = vec![OracleKind::FixtureState];
    passed.extend(unverified_background_protocol_oracle(&response, delivery));
    assert_fixture_contains(fixture, "key_state=enter");
    assert_fixture_value(fixture, "number-input", "42");

    Observation::delivered(passed, Evidence::default())
}

fn run_hotkey_action(fixture: &mut Fixture, addressing: &str, delivery: &str) -> Observation {
    let pre = snapshot(fixture);
    let journal_before = fixture.journal.snapshot();
    let mut hotkey_args = action_target_args(fixture, &pre, "keyboard-input", addressing, delivery);
    hotkey_args["key"] = serde_json::json!("h");
    hotkey_args["modifiers"] = serde_json::json!(["ctrl", "shift"]);
    let response = fixture.driver.call("press_key", hotkey_args);
    if let Some(code) = background_refusal_code(&response, delivery) {
        return refused_without_fixture_mutation(fixture, &journal_before, code, &response);
    }
    assert!(
        !response.is_error(),
        "{}: hotkey {addressing}/{delivery} failed: {}",
        fixture.name,
        response.text()
    );
    assert_fixture_contains(fixture, "key_state=hotkey");
    assert_fixture_value(fixture, "number-input", "42");
    #[cfg(target_os = "macos")]
    if fixture.name == "electron" && addressing == "px" && delivery == "foreground" {
        run_macos_selection_hotkeys(fixture);
    }
    let passed = unverified_background_protocol_oracle(&response, delivery);
    Observation::delivered_with_fixture_state(passed)
}

#[cfg(target_os = "macos")]
struct TextClipboardGuard {
    previous: Vec<u8>,
}

#[cfg(target_os = "macos")]
impl TextClipboardGuard {
    fn replace(text: &str) -> Self {
        let previous = Command::new("/usr/bin/pbpaste")
            .output()
            .expect("read macOS text pasteboard")
            .stdout;
        write_text_clipboard(text.as_bytes());
        Self { previous }
    }
}

#[cfg(target_os = "macos")]
impl Drop for TextClipboardGuard {
    fn drop(&mut self) {
        write_text_clipboard(&self.previous);
    }
}

#[cfg(target_os = "macos")]
fn write_text_clipboard(contents: &[u8]) {
    let mut child = Command::new("/usr/bin/pbcopy")
        .stdin(Stdio::piped())
        .spawn()
        .expect("start macOS text pasteboard writer");
    child
        .stdin
        .as_mut()
        .expect("pbcopy stdin")
        .write_all(contents)
        .expect("write macOS text pasteboard");
    assert!(
        child.wait().expect("wait for pbcopy").success(),
        "pbcopy failed"
    );
}

#[cfg(target_os = "macos")]
fn run_macos_selection_hotkeys(fixture: &mut Fixture) {
    const INITIAL: &str = "cua-hotkey-initial";
    const REPLACEMENT: &str = "cua-hotkey-replacement";
    const PASTED: &str = "cua-hotkey-pasted";

    let state = snapshot(fixture);
    let mut type_args = action_target_args(fixture, &state, "keyboard-input", "px", "foreground");
    type_args["text"] = serde_json::json!(INITIAL);
    let typed = fixture.driver.call("type_text", type_args);
    assert!(!typed.is_error(), "seed selection fixture: {}", typed.raw);
    assert_fixture_value(fixture, "keyboard-input", INITIAL);

    let select_all = |fixture: &mut Fixture| {
        let state = snapshot(fixture);
        let mut args = action_target_args(fixture, &state, "keyboard-input", "px", "foreground");
        args["key"] = serde_json::json!("a");
        args["modifiers"] = serde_json::json!(["cmd"]);
        let response = fixture.driver.call("press_key", args);
        assert!(!response.is_error(), "Cmd+A failed: {}", response.raw);
        assert_eq!(
            response.action_effect(),
            Some("unverifiable"),
            "generic hotkeys must retain the honest unverifiable contract: {}",
            response.raw
        );
    };

    select_all(fixture);
    let state = snapshot(fixture);
    let mut replace_args =
        action_target_args(fixture, &state, "keyboard-input", "px", "foreground");
    replace_args["text"] = serde_json::json!(REPLACEMENT);
    let replaced = fixture.driver.call("type_text", replace_args);
    assert!(!replaced.is_error(), "replace selection: {}", replaced.raw);
    assert_fixture_value(fixture, "keyboard-input", REPLACEMENT);

    select_all(fixture);
    let _clipboard = TextClipboardGuard::replace(PASTED);
    let state = snapshot(fixture);
    let mut paste_args = action_target_args(fixture, &state, "keyboard-input", "px", "foreground");
    paste_args["key"] = serde_json::json!("v");
    paste_args["modifiers"] = serde_json::json!(["cmd"]);
    let pasted = fixture.driver.call("press_key", paste_args);
    assert!(!pasted.is_error(), "Cmd+V failed: {}", pasted.raw);
    assert_eq!(
        pasted.action_effect(),
        Some("unverifiable"),
        "{}",
        pasted.raw
    );
    assert_fixture_value(fixture, "keyboard-input", PASTED);
}

fn run_scroll_action(fixture: &mut Fixture, addressing: &str, delivery: &str) -> Observation {
    let pre = snapshot(fixture);
    let journal_before = fixture.journal.snapshot();
    let mut args = action_target_args(fixture, &pre, "scroll-tall", addressing, delivery);
    let object = args.as_object_mut().expect("scroll arguments object");
    object.insert("direction".to_owned(), serde_json::json!("down"));
    object.insert("by".to_owned(), serde_json::json!("page"));
    object.insert("amount".to_owned(), serde_json::json!(2));
    let response = fixture.driver.call("scroll", args);
    if let Some(code) = background_refusal_code(&response, delivery) {
        return refused_without_fixture_mutation(fixture, &journal_before, code, &response);
    }
    assert!(
        !response.is_error(),
        "{}: scroll {addressing}/{delivery} failed: {}; raw={}",
        fixture.name,
        response.text(),
        response.raw
    );
    assert_native_hyprland_semantic_route(fixture, "scroll", addressing, delivery, &response);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if fixture_scroll_reached_viewport(&fixture.journal.snapshot()) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{}: two-page scroll did not advance by at least one viewport: {}; response={}; raw={}",
            fixture.name,
            fixture.journal.snapshot(),
            response.text(),
            response.raw
        );
        thread::sleep(Duration::from_millis(100));
    }
    delivered_observation()
}

fn run_drag_action(fixture: &mut Fixture, delivery: &str) -> Observation {
    let pre = snapshot(fixture);
    let journal_before = fixture.journal.snapshot();
    let source = require_element(&pre, "drag-source");
    let target = require_element(&pre, "drop-target");
    let origin = window_origin(fixture, &pre);
    let scale = screenshot_scale(&pre);
    let frames = element_frame_center(&pre, source).zip(element_frame_center(&pre, target));
    let ((from_x, from_y), (to_x, to_y)) = match frames {
        Some((from, to)) => (
            screenshot_local_point(from, origin, scale),
            screenshot_local_point(to, origin, scale),
        ),
        None if wayland_background_px_row(delivery) => ((0.0, 0.0), (0.0, 0.0)),
        None => (element_center(&pre, source), element_center(&pre, target)),
    };
    let response = fixture.driver.call(
        "drag",
        serde_json::json!({
            "pid": fixture.pid as i64,
            "window_id": fixture.wid,
            "from_x": from_x,
            "from_y": from_y,
            "to_x": to_x,
            "to_y": to_y,
            "duration_ms": 400,
            "steps": 20,
            "delivery_mode": delivery,
        }),
    );
    if let Some(code) = background_refusal_code(&response, delivery) {
        return refused_without_fixture_mutation(fixture, &journal_before, code, &response);
    }
    assert!(
        !response.is_error(),
        "{}: drag PX/{delivery} failed: {}; raw={}",
        fixture.name,
        response.text(),
        response.raw
    );
    assert_fixture_contains(fixture, "drag_status=dropped");
    delivered_observation()
}

fn run_child_window_action(fixture: &mut Fixture, addressing: &str, delivery: &str) -> Observation {
    let pre = snapshot(fixture);
    let journal_before = fixture.journal.snapshot();
    let args = action_target_args(fixture, &pre, "btn-open-child-window", addressing, delivery);
    let response = fixture.driver.call("click", args);
    if let Some(code) = background_refusal_code(&response, delivery) {
        return refused_without_fixture_mutation(fixture, &journal_before, code, &response);
    }
    assert!(
        !response.is_error(),
        "{}: child-window click {addressing}/{delivery} failed: {}",
        fixture.name,
        response.text()
    );
    assert_fixture_contains(fixture, "child_windows=1");
    assert_native_hyprland_semantic_route(fixture, "child_window", addressing, delivery, &response);
    delivered_observation()
}

fn run_editor_save_action(fixture: &mut Fixture, delivery: &str) -> Observation {
    let pre = snapshot(fixture);
    let journal_before = fixture.journal.snapshot();
    let text = format!("cua-editor-{delivery}");
    let initial_value = journal_before["editor-document"]["value"]
        .as_str()
        .unwrap_or_else(|| {
            panic!(
                "{}: editor fixture did not publish its initial value: {journal_before}",
                fixture.name
            )
        });
    let mut text_args = action_target_args(fixture, &pre, "editor-document", "ax", delivery);
    text_args
        .as_object_mut()
        .expect("editor type_text arguments object")
        .insert("text".to_owned(), serde_json::json!(text));
    let response = fixture.driver.call("type_text", text_args);
    if let Some(code) = background_refusal_code(&response, delivery) {
        return refused_without_fixture_mutation(fixture, &journal_before, code, &response);
    }
    assert!(
        !response.is_error(),
        "{}: editor type_text failed: {}",
        fixture.name,
        response.text()
    );
    let expected_value =
        assert_fixture_single_insertion(fixture, "editor-document", initial_value, &text);

    let post_text = snapshot(fixture);
    let journal_before_save = fixture.journal.snapshot();
    let save_args = action_target_args(fixture, &post_text, "editor-save", "ax", delivery);
    let response = fixture.driver.call("click", save_args);
    if let Some(code) = background_refusal_code(&response, delivery) {
        return refused_without_fixture_mutation(fixture, &journal_before_save, code, &response);
    }
    assert!(
        !response.is_error(),
        "{}: editor save failed: {}",
        fixture.name,
        response.text()
    );
    assert_fixture_text(
        fixture,
        "editor-status",
        &format!("editor_status=saved:{expected_value}"),
    );
    delivered_observation()
}

#[cfg(target_os = "linux")]
fn linux_real_pointer_input_available() -> bool {
    platform_linux::input::real_pointer_input_available()
}

#[cfg(not(target_os = "linux"))]
fn linux_real_pointer_input_available() -> bool {
    false
}

fn native_hyprland_semantic_input_available() -> bool {
    #[cfg(target_os = "linux")]
    {
        // AT-SPI does not need an input-plugin socket. DISPLAY can coexist
        // with native Wayland for XWayland clients in the same desktop.
        platform_linux::wayland::is_wayland() && platform_linux::wayland::hyprland::is_session()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

fn native_hyprland_semantic_case(
    available: bool,
    host: &str,
    action: &str,
    targeting: Targeting,
    delivery: Delivery,
) -> bool {
    // These fixture controls have proven focus-free AT-SPI actions. Do not
    // extend this to other PX targets merely because they accept a click.
    available
        && delivery == Delivery::Background
        && matches!(
            (host, action, targeting),
            ("electron" | "tauri", "left_click", Targeting::Px)
                | ("electron" | "tauri", "child_window", Targeting::Px)
                | ("electron", "scroll", Targeting::Ax)
        )
}

fn assert_native_hyprland_semantic_route(
    fixture: &Fixture,
    action: &str,
    addressing: &str,
    delivery: &str,
    response: &ToolResponse,
) {
    let targeting = match addressing {
        "ax" => Targeting::Ax,
        "px" => Targeting::Px,
        _ => Targeting::NotApplicable,
    };
    if delivery == "background"
        && native_hyprland_semantic_case(
            native_hyprland_semantic_input_available(),
            fixture.name,
            action,
            targeting,
            Delivery::Background,
        )
    {
        assert_eq!(
            response.action_route(),
            Some("accessibility"),
            "{}",
            response.raw
        );
        assert_eq!(
            response.action_delivery_mode(),
            Some("background"),
            "{}",
            response.raw
        );
    }
}

fn shared_case(spec: &HostSpec, action: &str, addressing: &str, delivery: &str) -> CaseSpec {
    shared_case_with_native_hyprland(
        spec,
        action,
        addressing,
        delivery,
        native_hyprland_semantic_input_available(),
    )
}

fn shared_case_with_native_hyprland(
    spec: &HostSpec,
    action: &str,
    addressing: &str,
    delivery: &str,
    native_hyprland: bool,
) -> CaseSpec {
    let targeting = match addressing {
        "ax" => Targeting::Ax,
        "px" => Targeting::Px,
        _ => Targeting::NotApplicable,
    };
    let delivery_kind = match delivery {
        "background" => Delivery::Background,
        "foreground" => Delivery::Foreground,
        _ => Delivery::NotApplicable,
    };
    let scenario = format!("{action}_{addressing}_{delivery}");
    let cell_id = format!("{}-{}-{scenario}", std::env::consts::OS, spec.name).replace('_', "-");
    let native_semantic =
        native_hyprland_semantic_case(native_hyprland, spec.name, action, targeting, delivery_kind);
    let linux_x11 = cfg!(target_os = "linux")
        && std::env::var_os("CUA_INJECT_SOCKET").is_none()
        && cua_driver_testkit::e2e::DisplayServer::current()
            == cua_driver_testkit::e2e::DisplayServer::X11;
    let expected_refusals = if native_semantic {
        Vec::new()
    } else if cfg!(target_os = "windows") && delivery_kind == Delivery::Background {
        match (spec.name, action, targeting) {
            // A posted wheel needs a visible page, and the sentinel covers this
            // one. An indexed scroll container goes through UIA's ScrollPattern
            // instead, with the host shielded from self-activation, so it is
            // delivered (and the focus sentinel proves nothing moved).
            ("electron", "right_click" | "double_click" | "drag", _)
            | ("electron", "scroll", Targeting::Px) => {
                vec![RefusalCode::TargetOccluded]
            }
            (
                "electron",
                "type_text" | "type_submit" | "press_key" | "hotkey" | "editor_save",
                _,
            ) => {
                vec![RefusalCode::BackgroundUnavailable]
            }
            ("tauri", "hotkey", _) | ("tauri", "scroll", Targeting::Px) => {
                vec![RefusalCode::BackgroundUnavailable]
            }
            ("tauri", "type_text" | "type_submit" | "editor_save", Targeting::Ax) => {
                vec![RefusalCode::BackgroundUnavailable]
            }
            ("tauri", "drag", Targeting::Px) => vec![RefusalCode::TargetOccluded],
            _ => Vec::new(),
        }
    } else if cfg!(target_os = "macos") && delivery_kind == Delivery::Background {
        match (spec.name, action, targeting) {
            ("electron", "type_text" | "type_submit" | "editor_save", Targeting::Ax) => {
                vec![RefusalCode::BackgroundUnavailable]
            }
            // Electron drops background wheel events, so scroll refuses.
            ("electron", "scroll", _) => vec![RefusalCode::BackgroundUnavailable],
            // The shared drag cell is a pointer-event drag, which the
            // background window-routed drag delivers (CUA-1207). Electron
            // takes it from the app's main process, which holds the button
            // that a window-routed press cannot.
            _ => Vec::new(),
        }
    } else if cfg!(target_os = "linux")
        && spec.name == "electron"
        && delivery_kind == Delivery::Background
    {
        // Chromium's X11 renderer drops synthetic input addressed to an
        // unfocused toplevel. Focus-free AT-SPI button actions are the
        // exception, by element or (on X11) at the button's pixel: they are
        // externally verified by the fixture and the focus/z-order/leak
        // sentinels. A scroll by element fires the element's (or its nearest
        // scrollable ancestor's) AT-SPI scroll action, also focus-free.
        if std::env::var_os("CUA_INJECT_SOCKET").is_some() {
            Vec::new()
        } else {
            match (action, targeting) {
                ("left_click" | "child_window" | "scroll", Targeting::Ax) => Vec::new(),
                ("left_click" | "child_window", Targeting::Px) if linux_x11 => Vec::new(),
                _ => vec![RefusalCode::BackgroundUnavailable],
            }
        }
    } else if cfg!(target_os = "linux")
        && spec.name == "tauri"
        && delivery_kind == Delivery::Background
    {
        // WebKitGTK accepts AT-SPI text writes without emitting the renderer's
        // user-input event, and its keyboard channel is focus-bound. The driver
        // must refuse those background keyboard composites instead of reporting
        // a successful write that the page never observes.
        match (action, targeting) {
            ("type_text" | "type_submit", _)
            | ("editor_save", Targeting::Ax)
            | ("press_key" | "hotkey", _) => {
                vec![RefusalCode::BackgroundUnavailable]
            }
            ("left_click" | "child_window", Targeting::Px)
                if cua_driver_testkit::e2e::DisplayServer::current()
                    == cua_driver_testkit::e2e::DisplayServer::Wayland
                    && !linux_real_pointer_input_available() =>
            {
                vec![RefusalCode::BackgroundUnavailable]
            }
            ("right_click" | "double_click" | "scroll", _) | ("drag", Targeting::Px)
                if !linux_real_pointer_input_available() =>
            {
                vec![RefusalCode::BackgroundUnavailable]
            }
            _ => Vec::new(),
        }
    } else if delivery_kind == Delivery::Foreground
        && targeting == Targeting::Ax
        && kwin_gates_element_gesture(action)
    {
        vec![RefusalCode::ForegroundUnavailable]
    } else {
        Vec::new()
    };
    let expected_refusal = !expected_refusals.is_empty();
    let mut oracles = vec![OracleKind::FixtureState];
    if delivery_kind == Delivery::Background {
        oracles.extend([
            OracleKind::Focus,
            OracleKind::ZOrder,
            OracleKind::NoLeakedInput,
        ]);
        if cua_driver_testkit::e2e::DisplayServer::current()
            != cua_driver_testkit::e2e::DisplayServer::Wayland
        {
            oracles.push(OracleKind::Cursor);
        }
        if !expected_refusal
            && cfg!(target_os = "windows")
            && (matches!(action, "press_key" | "hotkey" | "type_submit")
                || (action == "type_text" && targeting == Targeting::Px))
        {
            oracles.push(OracleKind::Protocol);
        }
    }
    let mut route = shared_web_route(
        cua_driver_testkit::e2e::Platform::current(),
        cua_driver_testkit::e2e::DisplayServer::current(),
        action,
        targeting,
        delivery_kind,
    )
    .unwrap_or_else(|error| panic!("{error}"));
    if native_semantic
        || (linux_x11
            && spec.name == "electron"
            && targeting == Targeting::Px
            && delivery_kind == Delivery::Background
            && matches!(action, "left_click" | "child_window"))
    {
        route = cua_driver_testkit::e2e::DriverRoute::LinuxAtSpiAction;
    } else if cfg!(target_os = "windows")
        && spec.name == "electron"
        && action == "left_click"
        && delivery_kind == Delivery::Background
    {
        route = cua_driver_testkit::e2e::DriverRoute::PostMessage;
    } else if cfg!(target_os = "macos")
        && targeting == Targeting::Px
        && delivery_kind == Delivery::Background
        && matches!(action, "left_click" | "child_window")
    {
        route = cua_driver_testkit::e2e::DriverRoute::MacosAxAction;
    }
    let case = CaseSpec::delivered(
        cell_id,
        spec.name,
        if spec.name == "electron" {
            "chromium"
        } else {
            "platform-webview"
        },
        action,
        targeting,
        delivery_kind,
        Scope::Window,
        route,
        oracles,
    );
    if expected_refusal {
        case.expecting_refusal(expected_refusals)
    } else {
        case
    }
}

#[test]
fn native_hyprland_semantic_declarations_require_delivery_and_all_background_oracles() {
    use cua_driver_testkit::e2e::{ContractExpectation, DriverRoute};

    for (host, action, addressing) in [
        ("electron", "left_click", "px"),
        ("tauri", "left_click", "px"),
        ("electron", "child_window", "px"),
        ("tauri", "child_window", "px"),
        ("electron", "scroll", "ax"),
    ] {
        let spec = HostSpec {
            name: host,
            path: PathBuf::new(),
            args: Vec::new(),
            title: "test",
        };
        let case = shared_case_with_native_hyprland(&spec, action, addressing, "background", true);
        assert_eq!(case.expected_behavior, ContractExpectation::Deliver);
        assert_eq!(case.driver_route, DriverRoute::LinuxAtSpiAction);
        for oracle in [
            OracleKind::FixtureState,
            OracleKind::Focus,
            OracleKind::ZOrder,
            OracleKind::NoLeakedInput,
        ] {
            assert!(case.oracles.contains(&oracle), "missing {oracle:?}");
        }
        let targeting = if addressing == "ax" {
            Targeting::Ax
        } else {
            Targeting::Px
        };
        assert!(
            !native_hyprland_semantic_case(false, host, action, targeting, Delivery::Background),
            "{host}/{action}: semantic route without native Hyprland input"
        );
        assert!(
            !native_hyprland_semantic_case(true, host, action, targeting, Delivery::Foreground),
            "{host}/{action}: foreground delivery must not take the semantic route"
        );
    }
    // Accepting a click is not proof of a focus-free AT-SPI action.
    for (host, action, targeting) in [
        ("electron", "right_click", Targeting::Px),
        ("tauri", "scroll", Targeting::Ax),
        ("electron", "left_click", Targeting::Ax),
        ("wkwebview", "left_click", Targeting::Px),
        ("webview2", "child_window", Targeting::Px),
    ] {
        assert!(
            !native_hyprland_semantic_case(true, host, action, targeting, Delivery::Background),
            "{host}/{action}/{targeting:?} is not a proven semantic cell"
        );
    }
}

fn cell_selected(case: &CaseSpec) -> bool {
    let Ok(filter) = std::env::var("CUA_E2E_CELL_FILTER") else {
        return true;
    };
    let mut parts = filter
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .peekable();
    parts.peek().is_none() || parts.any(|part| case.cell_id == part || case.cell_id.contains(part))
}

fn run_browser_tool_roundtrip(fixture: &mut Fixture) -> Observation {
    let session = format!("browser-v1-e2e-{}", fixture.pid);
    let started = fixture
        .driver
        .call("start_session", serde_json::json!({ "session": session }));
    assert!(
        !started.is_error(),
        "browser E2E session did not start: {}",
        started.raw
    );
    let prepared = fixture.driver.call(
        "browser_prepare",
        serde_json::json!({
            "pid": fixture.pid as i64,
            "session": session,
        }),
    );
    assert_eq!(
        prepared.structured()["prepared"].as_bool(),
        Some(true),
        "browser_prepare did not recognize the fixture's owned endpoint: {}",
        prepared.raw
    );
    let bind = fixture.driver.call(
        "get_browser_state",
        serde_json::json!({
            "pid": fixture.pid as i64,
            "window_id": fixture.wid,
            "session": session,
        }),
    );
    assert_eq!(
        bind.structured()["status"].as_str(),
        Some("ok"),
        "Electron browser binding failed: {}; raw={}",
        bind.text(),
        bind.raw
    );
    assert_eq!(
        bind.structured()["binding_quality"].as_str(),
        Some("exact"),
        "Electron browser binding must be exact: {}",
        bind.raw
    );
    assert_eq!(
        bind.structured()["binding_route"].as_str(),
        Some("embedded_single_page"),
        "Electron must exercise the bounded embedded-browser route: {}",
        bind.raw
    );
    let target_id = bind.structured()["target_id"]
        .as_str()
        .expect("bind target_id")
        .to_owned();
    let tab_id = bind.structured()["tabs"]
        .as_array()
        .and_then(|tabs| tabs.iter().find(|tab| tab["active"] == true))
        .and_then(|tab| tab["tab_id"].as_str())
        .expect("active tab_id")
        .to_owned();

    let active_tab = format!("tab_id={tab_id} active=true ");
    assert!(
        bind.text()
            .lines()
            .any(|line| line.starts_with(&active_tab)),
        "bind text must expose the active tab used for the next CDP command: {}",
        bind.text()
    );

    let command = |fixture: &mut Fixture, method: &str, params: serde_json::Value| {
        let result = fixture.driver.call(
            "browser_cdp",
            serde_json::json!({
                "target_id":target_id, "tab_id":tab_id, "session":session,
                "method":method, "params":params,
            }),
        );
        assert_eq!(
            result.structured()["status"],
            "ok",
            "{method}: {}",
            result.raw
        );
        result.structured().clone()
    };
    let before = command(
        fixture,
        "Runtime.evaluate",
        serde_json::json!({
            "expression":"document.getElementById('btn-increment').click(); document.getElementById('txt-input').focus()"
        }),
    );
    assert_fixture_text(fixture, "lbl-counter", "counter=1");
    command(
        fixture,
        "Input.insertText",
        serde_json::json!({"text":"browser-cdp"}),
    );
    assert_fixture_value(fixture, "txt-input", "browser-cdp");
    assert_fixture_text(fixture, "lbl-input-mirror", "mirror=browser-cdp");

    command(
        fixture,
        "Page.navigate",
        serde_json::json!({"url":"about:blank"}),
    );
    let blank = command(fixture, "Page.getFrameTree", serde_json::json!({}));
    assert_eq!(blank["result"]["frameTree"]["frame"]["url"], "about:blank");
    assert!(blank["nav_epoch"].as_u64().unwrap() > before["nav_epoch"].as_u64().unwrap());
    let ended = fixture
        .driver
        .call("end_session", serde_json::json!({ "session": session }));
    assert!(
        !ended.is_error(),
        "browser E2E session did not end: {}",
        ended.raw
    );
    delivered_observation()
}

fn run_browser_tool_refusal(fixture: &mut Fixture, expected: RefusalCode) -> Observation {
    let session = format!("browser-embedded-refusal-{}", fixture.pid);
    let started = fixture
        .driver
        .call("start_session", serde_json::json!({ "session": session }));
    assert!(
        !started.is_error(),
        "browser refusal session did not start: {}",
        started.raw
    );
    let journal_before = fixture.journal.snapshot();
    let response = fixture.driver.call(
        "get_browser_state",
        serde_json::json!({
            "pid": fixture.pid as i64,
            "window_id": fixture.wid,
            "session": session,
        }),
    );
    let code = response.structured()["refusal"]["code"]
        .as_str()
        .and_then(RefusalCode::from_driver_code)
        .unwrap_or_else(|| {
            panic!(
                "embedded browser did not refuse structurally: {}",
                response.raw
            )
        });
    assert_eq!(
        code, expected,
        "embedded browser returned the wrong refusal: {}",
        response.raw
    );
    assert_eq!(
        fixture.journal.snapshot(),
        journal_before,
        "browser refusal mutated the fixture journal"
    );
    let ended = fixture
        .driver
        .call("end_session", serde_json::json!({ "session": session }));
    assert!(
        !ended.is_error(),
        "browser refusal session did not end: {}",
        ended.raw
    );
    Observation::refused(
        code,
        vec![OracleKind::FixtureState],
        response.text(),
        Evidence::default(),
    )
}

fn embedded_browser_case(spec: &HostSpec) -> CaseSpec {
    let mut oracles = vec![
        OracleKind::FixtureState,
        OracleKind::Focus,
        OracleKind::ZOrder,
        OracleKind::NoLeakedInput,
    ];
    if cua_driver_testkit::e2e::DisplayServer::current()
        != cua_driver_testkit::e2e::DisplayServer::Wayland
    {
        oracles.push(OracleKind::Cursor);
    }
    let case = CaseSpec::delivered(
        format!(
            "{}-{}-browser-tool-roundtrip",
            std::env::consts::OS,
            spec.name
        ),
        spec.name,
        if spec.name == "electron" {
            "chromium"
        } else {
            "platform-webview"
        },
        "browser_tool_roundtrip",
        Targeting::Page,
        Delivery::Background,
        Scope::Window,
        cua_driver_testkit::e2e::DriverRoute::Cdp,
        oracles,
    );
    match embedded_browser_refusal(spec) {
        None => case,
        Some(code) => case.expecting_refusal(vec![code]),
    }
}

/// The niri harness uses floating windows, whose exact placement and PID
/// the browser route can attest. Require the full Electron round trip there too.
fn embedded_browser_refusal(spec: &HostSpec) -> Option<RefusalCode> {
    (spec.name != "electron").then_some(RefusalCode::BrowserRouteUnavailable)
}

#[test]
#[ignore]
fn embedded_browser_routes_are_exact_or_refused() {
    let mut failure = None;
    let mut selected = 0usize;
    for spec in embedded_browser_specs() {
        let case = embedded_browser_case(&spec);
        if !cell_selected(&case) {
            continue;
        }
        selected += 1;
        let result = match embedded_browser_refusal(&spec) {
            None => run_host_case_with_outcome(case, &spec, run_browser_tool_roundtrip),
            Some(code) => run_host_case_with_outcome(case, &spec, |fixture| {
                run_browser_tool_refusal(fixture, code)
            }),
        };
        if failure.is_none() {
            failure = result;
        }
    }
    if selected == 0
        && std::env::var("CUA_E2E_CELL_FILTER").is_ok_and(|filter| !filter.trim().is_empty())
    {
        eprintln!("no embedded-browser rows matched CUA_E2E_CELL_FILTER");
        return;
    }
    assert!(
        selected > 0,
        "no embedded-browser cells were selected; check CUA_E2E_HARNESS_FILTER"
    );
    resume_first_failure(failure);
}

/// A background Cmd+V to a WebKit page runs the app's Edit > Paste: AppKit
/// sends a key equivalent only to the active app, and WebKit pastes only from
/// the `paste:` action (#5355). Each row must put the clipboard in the page
/// field it names.
#[cfg(target_os = "macos")]
#[test]
#[ignore]
fn webkit_background_paste_runs_the_edit_menu_item() {
    const PASTED: &str = "cua-background-paste";
    let mut failure = None;
    let mut selected = 0usize;
    let paste_specs = host_specs()
        .into_iter()
        .filter(|spec| matches!(spec.name, "tauri" | "wkwebview"))
        .collect::<Vec<_>>();
    let paste_hosts = paste_specs.len();
    for spec in paste_specs {
        for addressing in ["ax", "px"] {
            let oracles = vec![
                OracleKind::FixtureState,
                OracleKind::Focus,
                OracleKind::ZOrder,
                OracleKind::NoLeakedInput,
                OracleKind::Cursor,
            ];
            let case = CaseSpec::delivered(
                format!("macos-{}-paste-hotkey-{addressing}-background", spec.name),
                spec.name,
                "platform-webview",
                "paste_hotkey",
                if addressing == "ax" {
                    Targeting::Ax
                } else {
                    Targeting::Px
                },
                Delivery::Background,
                Scope::Window,
                cua_driver_testkit::e2e::DriverRoute::MacosAxAction,
                oracles,
            );
            if !cell_selected(&case) {
                continue;
            }
            selected += 1;
            let result = run_host_case_with_outcome(case, &spec, |fixture| {
                let _clipboard = TextClipboardGuard::replace(PASTED);
                let state = snapshot(fixture);
                let mut args =
                    action_target_args(fixture, &state, "keyboard-input", addressing, "background");
                args["key"] = serde_json::json!("v");
                args["modifiers"] = serde_json::json!(["cmd"]);
                let response = fixture.driver.call("press_key", args);
                assert!(
                    !response.is_error(),
                    "{}: background Cmd+V ({addressing}) failed: {}",
                    fixture.name,
                    response.raw
                );
                assert!(
                    response.text().contains("the menu command Edit > Paste"),
                    "{}: background Cmd+V ({addressing}) did not run Edit > Paste: {}",
                    fixture.name,
                    response.raw
                );
                assert_fixture_value(fixture, "keyboard-input", PASTED);
                delivered_observation()
            });
            if failure.is_none() {
                failure = result;
            }
        }
    }
    // A harness filter that keeps no WebKit host (for example electron alone)
    // legitimately selects nothing, and so may a cell filter aimed at another
    // row. A filter that keeps tauri or wkwebview must run their paste rows.
    let cell_filtered =
        std::env::var("CUA_E2E_CELL_FILTER").is_ok_and(|filter| !filter.trim().is_empty());
    if selected == 0 && (paste_hosts == 0 || cell_filtered) {
        eprintln!("no WebKit paste rows matched CUA_E2E_HARNESS_FILTER or CUA_E2E_CELL_FILTER");
        return;
    }
    assert!(selected > 0, "no WebKit paste cells were selected");
    resume_first_failure(failure);
}

/// set_value with a numeric-looking value on a web text input puts that exact
/// text in the page. Chromium takes a CFNumber AXValue write on a text input
/// as success and empties the field.
#[cfg(target_os = "macos")]
#[test]
#[ignore]
fn web_set_value_keeps_numeric_text_exact() {
    const VALUE: &str = "007";
    let mut failure = None;
    let mut selected = 0usize;
    for spec in host_specs() {
        let case = CaseSpec::delivered(
            format!("macos-{}-set-value-numeric-text-ax-background", spec.name),
            spec.name,
            "platform-webview",
            "set_value_numeric_text",
            Targeting::Ax,
            Delivery::Background,
            Scope::Window,
            cua_driver_testkit::e2e::DriverRoute::MacosAxValue,
            vec![OracleKind::FixtureState],
        );
        if !cell_selected(&case) {
            continue;
        }
        selected += 1;
        let result = run_host_case_with_outcome(case, &spec, |fixture| {
            let state = snapshot(fixture);
            let mut args =
                action_target_args(fixture, &state, "keyboard-input", "ax", "background");
            args.as_object_mut()
                .expect("action arguments object")
                .remove("delivery_mode");
            args["value"] = serde_json::json!(VALUE);
            let response = fixture.driver.call("set_value", args);
            assert!(
                !response.is_error(),
                "{}: set_value failed: {}",
                fixture.name,
                response.raw
            );
            assert_fixture_value(fixture, "keyboard-input", VALUE);
            delivered_observation()
        });
        if failure.is_none() {
            failure = result;
        }
    }
    let filtered = ["CUA_E2E_HARNESS_FILTER", "CUA_E2E_CELL_FILTER"]
        .iter()
        .any(|name| std::env::var(name).is_ok_and(|filter| !filter.trim().is_empty()));
    if selected == 0 && filtered {
        eprintln!("no web set_value rows matched CUA_E2E_HARNESS_FILTER or CUA_E2E_CELL_FILTER");
        return;
    }
    assert!(selected > 0, "no web set_value cells were selected");
    resume_first_failure(failure);
}

/// A click on a segment of a Chromium date input focuses it, and text typed in front fills it.
/// Chromium offers no press on a segment and ignores several characters in one key event (#10921).
#[cfg(target_os = "macos")]
#[test]
#[ignore]
fn chromium_date_segments_take_focus_and_typed_text() {
    let Some(spec) = host_specs()
        .into_iter()
        .find(|spec| spec.name == "electron")
    else {
        eprintln!("CUA_E2E_HARNESS_FILTER keeps no Chromium host");
        return;
    };
    let case = CaseSpec::delivered(
        "macos-electron-date-segments-type-text-ax-foreground".to_owned(),
        spec.name,
        "chromium",
        "type_date_segments",
        Targeting::Ax,
        Delivery::Foreground,
        Scope::Window,
        cua_driver_testkit::e2e::DriverRoute::MacosCgEventHid,
        vec![OracleKind::FixtureState],
    );
    if !cell_selected(&case) {
        eprintln!("the date segment row did not match CUA_E2E_CELL_FILTER");
        return;
    }
    let failure = run_host_case_with_outcome(case, &spec, |fixture| {
        for (segment, text) in [("Month", "01"), ("Day", "21"), ("Year", "2027")] {
            let state = snapshot(fixture);
            let args = action_target_args(fixture, &state, segment, "ax", "background");
            let clicked = fixture.driver.call("click", args);
            assert!(
                !clicked.is_error() && clicked.action_effect() == Some("confirmed"),
                "the click did not focus {segment}: {}",
                clicked.raw
            );
            let state = snapshot(fixture);
            let mut args = action_target_args(fixture, &state, segment, "ax", "foreground");
            args["text"] = serde_json::json!(text);
            let typed = fixture.driver.call("type_text", args);
            assert!(!typed.is_error(), "typing {segment} failed: {}", typed.raw);
        }
        assert_fixture_value(fixture, "date-input", "2027-01-21");
        assert_fixture_value(fixture, "number-input", "42");
        delivered_observation()
    });
    resume_first_failure(failure);
}

#[test]
#[ignore]
fn shared_web_action_matrix_is_state_verified() {
    let mut failure = None;
    let mut selected = 0usize;
    for spec in host_specs() {
        let mut sdk_case = shared_case(&spec, "left_click", "ax", "background");
        sdk_case.cell_id.push_str("-typed-sdk");
        if cell_selected(&sdk_case) {
            selected += 1;
            let result = run_host_case_with_outcome(sdk_case, &spec, run_typed_sdk_native_window);
            if failure.is_none() {
                failure = result;
            }
        }
        // Keep SDK lifecycle, child windows and persisted editor state cold.
        // The other cells get a new document, recording and sentinel each.
        let mut session = HostSession::for_matrix();
        for (action, marker) in [
            ("left_click", "last_action=left_click"),
            ("right_click", "last_action=right_click"),
            ("double_click", "last_action=double_click"),
        ] {
            for addressing in ["ax", "px"] {
                for delivery in ["background", "foreground"] {
                    let case = shared_case(&spec, action, addressing, delivery);
                    if !cell_selected(&case) {
                        continue;
                    }
                    selected += 1;
                    let result = run_cell(case, &spec, &mut session, |fixture| {
                        run_pointer_action(fixture, action, addressing, delivery, marker)
                    });
                    if failure.is_none() {
                        failure = result;
                    }
                }
            }
        }
        for (action, run) in [
            (
                "type_text",
                run_text_action as fn(&mut Fixture, &str, &str) -> Observation,
            ),
            (
                "type_submit",
                run_type_submit_action as fn(&mut Fixture, &str, &str) -> Observation,
            ),
            (
                "press_key",
                run_press_key_action as fn(&mut Fixture, &str, &str) -> Observation,
            ),
            (
                "hotkey",
                run_hotkey_action as fn(&mut Fixture, &str, &str) -> Observation,
            ),
            (
                "scroll",
                run_scroll_action as fn(&mut Fixture, &str, &str) -> Observation,
            ),
            (
                "child_window",
                run_child_window_action as fn(&mut Fixture, &str, &str) -> Observation,
            ),
        ] {
            if action == "child_window" {
                session = HostSession::default();
            }
            for addressing in ["ax", "px"] {
                for delivery in ["background", "foreground"] {
                    let case = shared_case(&spec, action, addressing, delivery);
                    if !cell_selected(&case) {
                        continue;
                    }
                    selected += 1;
                    let result = run_cell(case, &spec, &mut session, |fixture| {
                        run(fixture, addressing, delivery)
                    });
                    if failure.is_none() {
                        failure = result;
                    }
                }
            }
        }
        for delivery in ["background", "foreground"] {
            let case = shared_case(&spec, "drag", "px", delivery);
            if !cell_selected(&case) {
                continue;
            }
            selected += 1;
            let result = run_host_case_with_outcome(case, &spec, |fixture| {
                run_drag_action(fixture, delivery)
            });
            if failure.is_none() {
                failure = result;
            }
        }
        for delivery in ["background", "foreground"] {
            let case = shared_case(&spec, "editor_save", "ax", delivery);
            if cell_selected(&case) {
                selected += 1;
                let result = run_host_case_with_outcome(case, &spec, |fixture| {
                    run_editor_save_action(fixture, delivery)
                });
                if failure.is_none() {
                    failure = result;
                }
            }
        }
    }
    assert!(
        selected > 0,
        "no shared E2E cells were selected; check CUA_E2E_HARNESS_FILTER and CUA_E2E_CELL_FILTER"
    );
    resume_first_failure(failure);
}

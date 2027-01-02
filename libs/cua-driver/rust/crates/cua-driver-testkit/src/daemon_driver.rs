// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The driver's primitives over the daemon socket, on one connection.

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use cua_driver_core::daemon::{DaemonRequest, DaemonResponse, ToolObservationOrigin};
use cua_driver_core::ipc::{ConnectPolicy, ExchangeError, LocalIpcClient};
use serde_json::Value;

use crate::daemon::TestDaemon;
use crate::driver::{BehaviorRecording, Driver};
use crate::paths::{driver_binary, ensure_driver_binary};
use crate::reaper::ChildReaper;
use crate::response::ToolResponse;
use crate::CALL_TIMEOUT;

/// A connection to a cua-driver daemon, usually one it spawned. Session state
/// lasts as long as the connection. The daemon (and any apps spawned through [`reaper`]) are
/// reaped when this value drops.
///
/// [`reaper`]: DaemonDriver::reaper
pub struct DaemonDriver {
    reaper: ChildReaper,
    _daemon: Option<TestDaemon>,
    socket: String,
    connection: Option<Connection>,
    recording_dir: Option<PathBuf>,
    recording_state_timeout_ms: Option<u64>,
    behavior_video: BehaviorVideo,
    record_video: bool,
}

/// One open connection and the session that ends with it.
struct Connection {
    client: LocalIpcClient,
    session: String,
}

impl Connection {
    /// `policy` says whether to wait for a daemon that is not there yet.
    fn open(socket: &str, policy: ConnectPolicy) -> Result<Self, String> {
        static SEQUENCE: AtomicU64 = AtomicU64::new(1);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let session = format!("testkit-{}-{sequence}", std::process::id());
        let client = LocalIpcClient::connect(socket, policy)
            .map_err(|error| format!("CuaDriver daemon not listening at {socket}: {error}"))?;
        let mut connection = Self { client, session };
        connection.exchange(DaemonRequest::new("session_begin"), CALL_TIMEOUT)?;
        Ok(connection)
    }

    /// `Err` leaves the connection unusable: a late reply would answer the
    /// next request.
    fn exchange(
        &mut self,
        request: DaemonRequest,
        timeout: Duration,
    ) -> Result<DaemonResponse, String> {
        let request = DaemonRequest {
            session_id: Some(self.session.clone()),
            ..request
        };
        let line = serde_json::to_vec(&request).expect("serialize daemon request");
        let reply = self.client.exchange_line(&line, Instant::now() + timeout);
        let reply = reply.map_err(|error| match error {
            ExchangeError::TimedOut { .. } => {
                timeout_error_message(request.name.as_deref().unwrap_or(&request.method), timeout)
            }
            error => format!("daemon connection lost: {error:?}"),
        })?;
        serde_json::from_str(&reply).map_err(|_| format!("bad json: {reply}"))
    }
}

/// Where the per-cell behavioral clip is in its lifecycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BehaviorVideo {
    NotStarted,
    Recording(Instant),
    Stopped,
}

static RECORDING_SEQUENCE: AtomicU64 = AtomicU64::new(1);
// ScreenCaptureKit can acknowledge capture before SCRecordingOutput has
// durably emitted its first sample. This total includes the 300 ms baseline
// settle and keeps immediate-refusal trajectories from finalizing empty.
const MIN_BEHAVIOR_RECORDING_DURATION: Duration = Duration::from_millis(750);
// A recorded macOS action includes one synchronous window capture before and
// after dispatch. Keep the ordinary timeout for every other platform and for
// the recording controls themselves.
const MACOS_RECORDED_CALL_TIMEOUT: Duration = Duration::from_secs(CALL_TIMEOUT.as_secs() * 3);

// `browser_prepare` waits up to 30 s for a browser it launches and then
// connects to it, which can pass the base ceiling on a loaded runner.
const BROWSER_PREPARE_CALL_TIMEOUT: Duration = Duration::from_secs(CALL_TIMEOUT.as_secs() * 3);

fn call_timeout(recording_started: bool, tool: &str, is_macos: bool) -> Duration {
    if tool == "browser_prepare" {
        return BROWSER_PREPARE_CALL_TIMEOUT;
    }
    let recording_meta_tool = matches!(
        tool,
        "start_recording" | "stop_recording" | "get_recording_state"
    );
    if is_macos && recording_started && !recording_meta_tool {
        MACOS_RECORDED_CALL_TIMEOUT
    } else {
        CALL_TIMEOUT
    }
}

fn timeout_error_message(tool: &str, timeout: Duration) -> String {
    format!("TIMEOUT (>{}s) on {tool}", timeout.as_secs())
}

fn needs_video(mode: Option<&str>, label: &str) -> bool {
    // Both rows inspect the actual frames. Unknown settings fail closed.
    mode != Some("retry")
        || matches!(
            label,
            "environment-preflight" | "window-agent-cursor-first-actions-video"
        )
}

impl DaemonDriver {
    /// Spawn a daemon and connect to it.
    /// Returns `None` (with a skip message) if the binary isn't built — the
    /// caller's test should early-return so an un-built binary skips, not fails.
    /// `CUA_TEST_REQUIRE_DRIVER_BIN=1` makes a missing binary panic instead.
    pub fn spawn() -> Option<Self> {
        Self::spawn_internal(&[], None, false, true)
    }

    /// Spawn through the exact binary selected by the caller.
    pub fn spawn_with_binary(bin: impl Into<PathBuf>) -> Option<Self> {
        Self::spawn_internal_with_binary(bin.into(), &[], None, false, true)
    }

    /// Spawn the driver with a stable recording label for artifact naming.
    pub fn spawn_named(recording_label: &str) -> Option<Self> {
        Self::spawn_internal(&[], Some(recording_label), false, true)
    }

    /// Spawn the driver without allocating behavior artifacts, for a test
    /// whose oracle is the driver's first accessibility snapshot: a
    /// behavioral recording walks the tree on its own turns before the test
    /// could take that snapshot.
    pub fn spawn_unrecorded() -> Option<Self> {
        Self::spawn_internal(&[], None, false, false)
    }

    /// Spawn a named driver with the native cursor overlay enabled.
    ///
    /// Most testkit daemons disable the overlay so unrelated behavior tests
    /// cannot paint over their own pixel oracles. Cursor-specific E2E tests
    /// opt in through this constructor.
    pub fn spawn_named_with_overlay(recording_label: &str) -> Option<Self> {
        Self::spawn_internal(&[], Some(recording_label), true, true)
    }

    /// Spawn a named driver with environment variables scoped to this child.
    pub fn spawn_named_with_env(recording_label: &str, env: &[(&str, &str)]) -> Option<Self> {
        Self::spawn_internal(env, Some(recording_label), false, true)
    }

    /// Spawn a named overlay-enabled driver with environment variables scoped
    /// to this child.
    pub fn spawn_named_with_overlay_and_env(
        recording_label: &str,
        env: &[(&str, &str)],
    ) -> Option<Self> {
        Self::spawn_internal(env, Some(recording_label), true, true)
    }

    /// Connect to an already-running installed daemon.
    pub fn spawn_daemon_proxy_named(socket: &str, recording_label: &str) -> Option<Self> {
        Self::connect_to_installed(socket, Some(recording_label), true)
    }

    /// Connect to an installed daemon without allocating behavior artifacts.
    /// Used for post-restart continuity checks after the visible trajectory has
    /// already been captured by the same test case.
    pub fn spawn_daemon_proxy_unrecorded(socket: &str) -> Option<Self> {
        Self::connect_to_installed(socket, None, false)
    }

    fn connect_to_installed(
        socket: &str,
        recording_label: Option<&str>,
        prepare_recording: bool,
    ) -> Option<Self> {
        let connection = Connection::open(socket, ConnectPolicy::ONCE)
            .inspect_err(|error| {
                eprintln!("[testkit] {error}");
                if cfg!(target_os = "macos") {
                    eprintln!(
                        "[testkit] run `./scripts/install-local.sh` and \
                         `cua-driver permissions grant`; skipping"
                    );
                }
            })
            .ok()?;
        let driver = Self::over(connection, socket, ChildReaper::new(), None);
        Some(driver.recorded(recording_label, prepare_recording))
    }

    /// The socket of the daemon behind this driver, for another client of it.
    pub fn socket(&self) -> &str {
        &self.socket
    }

    pub fn spawn_peer_unrecorded(&self) -> Option<Self> {
        Self::spawn_daemon_proxy_unrecorded(&self.socket)
    }

    /// Spawn the driver with extra environment variables set on the child.
    pub fn spawn_with_env(env: &[(&str, &str)]) -> Option<Self> {
        Self::spawn_internal(env, None, false, true)
    }

    /// Spawn the driver with its cursor overlay and extra environment.
    pub fn spawn_with_overlay_and_env(env: &[(&str, &str)]) -> Option<Self> {
        Self::spawn_internal(env, None, true, false)
    }

    fn spawn_internal(
        env: &[(&str, &str)],
        recording_label: Option<&str>,
        overlay_enabled: bool,
        prepare_recording: bool,
    ) -> Option<Self> {
        Self::spawn_internal_with_binary(
            driver_binary(),
            env,
            recording_label,
            overlay_enabled,
            prepare_recording,
        )
    }

    fn spawn_internal_with_binary(
        bin: PathBuf,
        env: &[(&str, &str)],
        recording_label: Option<&str>,
        overlay_enabled: bool,
        prepare_recording: bool,
    ) -> Option<Self> {
        if !ensure_driver_binary(&bin) {
            return None;
        }
        let mut reaper = ChildReaper::new();
        let daemon = if overlay_enabled {
            TestDaemon::spawn_with_overlay(&bin, &mut reaper, env)?
        } else {
            TestDaemon::spawn(&bin, &mut reaper, env)?
        };
        let socket = daemon.socket.clone();
        let connection = Connection::open(&socket, ConnectPolicy::STARTUP)
            .inspect_err(|error| eprintln!("[testkit] {error}"))
            .ok()?;
        let driver = Self::over(connection, &socket, reaper, Some(daemon));
        Some(driver.recorded(recording_label, prepare_recording))
    }

    fn over(
        connection: Connection,
        socket: &str,
        reaper: ChildReaper,
        daemon: Option<TestDaemon>,
    ) -> Self {
        Self {
            reaper,
            _daemon: daemon,
            socket: socket.to_owned(),
            connection: Some(connection),
            recording_dir: None,
            recording_state_timeout_ms: None,
            behavior_video: BehaviorVideo::NotStarted,
            record_video: true,
        }
    }

    fn recorded(mut self, label: Option<&str>, prepare: bool) -> Self {
        if prepare {
            self.prepare_e2e_recording(label);
        }
        self
    }

    /// macOS GUI harness tests need the installed, TCC-authorized daemon path.
    ///
    /// A raw `target/debug/cua-driver` daemon has no Screen Recording grant of
    /// its own and can lose window titles. The installed daemon is the product
    /// path agents use, so ignored GUI tests connect to an already-running one
    /// and skip with a clear note when it is absent.
    #[cfg(target_os = "macos")]
    pub fn spawn_macos_daemon_proxy_named(recording_label: &str) -> Option<Self> {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        let socket = std::env::var("CUA_E2E_MACOS_DAEMON_SOCKET")
            .unwrap_or_else(|_| format!("{home}/Library/Caches/cua-driver/cua-driver.sock"));
        Self::spawn_daemon_proxy_named(&socket, recording_label)
    }

    pub fn daemon_socket(&self) -> &str {
        &self.socket
    }

    pub fn daemon_pid(&self) -> Option<u32> {
        self._daemon.as_ref().map(|daemon| daemon.pid)
    }

    /// Isolated per-user state root (`HOME`, XDG/AppData directories) given to
    /// the test-owned daemon, or `None` for external-daemon proxies and spawns
    /// that passed [`crate::SHARE_HOST_STATE`].
    pub fn state_root(&self) -> Option<&std::path::Path> {
        self._daemon.as_ref().and_then(TestDaemon::state_root)
    }

    fn prepare_e2e_recording(&mut self, explicit_label: Option<&str>) {
        let Some(root) = std::env::var_os("CUA_E2E_RECORDINGS_ROOT") else {
            return;
        };
        let sequence = RECORDING_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let thread_name = std::thread::current()
            .name()
            .unwrap_or("unnamed-test")
            .to_owned();
        let label = recording_label(explicit_label.unwrap_or(&thread_name));
        self.record_video = needs_video(std::env::var("CUA_E2E_VIDEO").ok().as_deref(), &label);
        let output_dir =
            PathBuf::from(root).join(format!("{label}-pid{}-{sequence:03}", std::process::id()));
        std::fs::create_dir_all(&output_dir).unwrap_or_else(|error| {
            panic!("could not prepare E2E recording directory for {thread_name}: {error}")
        });
        let runner_console = crate::windows_setup::minimize_hosted_runner_console();
        let runner_console_status = runner_console.as_deref().unwrap_or("error");
        let manifest = serde_json::json!({
            "schema": "cua-e2e-trajectory/v1",
            "label": label,
            "rust_test_thread": thread_name,
            "process_id": std::process::id(),
            "daemon_pid": self.daemon_pid(),
            "sequence": sequence,
            "behavior_video": {
                "status": "pending",
                "requested": self.record_video,
                "baseline_settle_ms": if self.record_video { 300 } else { 0 },
                "minimum_duration_ms": if self.record_video { MIN_BEHAVIOR_RECORDING_DURATION.as_millis() as u64 } else { 0 }
            },
            "hosted_runner_console": {
                "status": runner_console_status
            }
        });
        std::fs::write(
            output_dir.join("trajectory.json"),
            serde_json::to_vec_pretty(&manifest).unwrap_or_default(),
        )
        .expect("write prepared E2E trajectory manifest");
        eprintln!(
            "[testkit] prepared E2E evidence directory {}",
            output_dir.display()
        );
        self.recording_dir = Some(output_dir);
        if let Err(error) = runner_console {
            panic!("hosted-runner console cleanup failed before fixture setup: {error}");
        }
    }

    /// Close this cell before any reset calls. Never let setup for a new
    /// document append to the previous cell's transcript or recording.
    pub fn finish_cell(&mut self) {
        let Some(dir) = self.recording_dir.clone() else {
            return;
        };
        let _ = self.stop_e2e_recording();
        assert!(
            !dir.join("recording-error.txt").exists(),
            "failed to close trajectory {}",
            dir.display()
        );
        self.recording_dir = None;
        self.recording_state_timeout_ms = None;
        self.behavior_video = BehaviorVideo::NotStarted;
    }

    pub fn prepare_next_cell(&mut self, label: &str) {
        assert!(self.recording_dir.is_none());
        self.prepare_e2e_recording(Some(label));
    }

    /// Configure the per-turn application-state budget before behavioral capture starts.
    pub fn set_behavior_recording_state_timeout_ms(&mut self, timeout_ms: u64) {
        assert!(
            self.behavior_video == BehaviorVideo::NotStarted,
            "configure the state timeout before behavioral recording starts"
        );
        self.recording_state_timeout_ms = Some(timeout_ms);
    }

    /// Begin the behavioral clip after fixture readiness and foreground or
    /// background posture have been established. The settle interval gives
    /// the video backend time to encode a visible baseline before dispatch.
    pub fn start_behavior_recording(&mut self) {
        self.start_behavior_recording_with(true);
    }

    /// [`Self::start_behavior_recording`] without the per-turn accessibility
    /// walks, for a fixture that publishes no accessibility tree. The
    /// trajectory declares it, so the validator accepts turns whose state is
    /// classified `state_capture_disabled`.
    pub fn start_behavior_recording_without_accessibility_tree(&mut self) {
        self.start_behavior_recording_with(false);
    }

    fn start_behavior_recording_with(&mut self, include_accessibility_tree: bool) {
        let Some(output_dir) = self.recording_dir.clone() else {
            return;
        };
        if self.behavior_video != BehaviorVideo::NotStarted {
            return;
        }
        let mut args = serde_json::json!({
            "output_dir": output_dir.to_string_lossy(),
            "record_video": self.record_video,
            "include_accessibility_tree": include_accessibility_tree
        });
        if let Some(timeout_ms) = self.recording_state_timeout_ms {
            args["state_timeout_ms"] = timeout_ms.into();
        }
        let response = self.call("start_recording", args);
        let video_active = response.structured()["video_active"]
            .as_bool()
            .unwrap_or(false);
        if response.is_error()
            || response.structured()["enabled"] != true
            || self.record_video != video_active
        {
            update_behavior_video_status(&output_dir, "error");
            panic!(
                "E2E trajectory did not start after setup: {}; structured={}",
                response.text(),
                response.structured()
            );
        }
        self.behavior_video = BehaviorVideo::Recording(Instant::now());
        if !include_accessibility_tree {
            declare_accessibility_tree_disabled(&output_dir);
        }
        update_behavior_video_status(&output_dir, "started");
        if self.record_video {
            std::thread::sleep(Duration::from_millis(300));
        }
        mark_behavior_video_baseline_ready(&output_dir);
        eprintln!(
            "[testkit] behavioral E2E trajectory started at {}",
            output_dir.display()
        );
    }

    /// End the behavioral clip now, so the test can inspect the video it
    /// recorded. Returns the finalized `recording.mp4`, or `None` when no clip
    /// was recorded or it failed to finalize (`recording-error.txt` says why).
    pub fn finish_behavior_recording(&mut self) -> Option<PathBuf> {
        self.stop_e2e_recording()
    }

    fn stop_e2e_recording(&mut self) -> Option<PathBuf> {
        let output_dir = self.recording_dir.clone()?;
        let started_at = match self.behavior_video {
            BehaviorVideo::Stopped => return None,
            BehaviorVideo::NotStarted => {
                let message = "E2E behavioral video boundary was never reached; fixture setup or posture failed before capture";
                eprintln!("[testkit] {message}");
                let _ = std::fs::write(output_dir.join("recording-error.txt"), message);
                return None;
            }
            BehaviorVideo::Recording(started_at) => started_at,
        };
        let remaining = remaining_behavior_recording_time(started_at.elapsed());
        if self.record_video && !remaining.is_zero() {
            std::thread::sleep(remaining);
        }
        self.behavior_video = BehaviorVideo::Stopped;
        let response = self.call("stop_recording", serde_json::json!({}));
        if !self.record_video && !response.is_error() && response.structured()["enabled"] == false {
            update_behavior_video_status(&output_dir, "finalized");
            return None;
        }
        let video_path = output_dir.join("recording.mp4");
        let valid_video = self.record_video
            && !response.is_error()
            && response.structured()["last_video_path"].as_str().is_some()
            && std::fs::metadata(&video_path)
                .map(|metadata| metadata.len() > 0)
                .unwrap_or(false);
        if valid_video {
            update_behavior_video_status(&output_dir, "finalized");
            eprintln!("[testkit] finalized E2E video at {}", video_path.display());
            return Some(video_path);
        }

        let message = format!(
            "E2E trajectory failed to finalize at {}: {}",
            video_path.display(),
            response.text()
        );
        eprintln!("[testkit] {message}");
        update_behavior_video_status(&output_dir, "error");
        let _ = std::fs::create_dir_all(&output_dir);
        let _ = std::fs::write(output_dir.join("recording-error.txt"), message);
        None
    }

    /// Mutable access to the child reaper, e.g. to launch a target app whose
    /// lifetime should be tied to this driver.
    pub fn reaper(&mut self) -> &mut ChildReaper {
        &mut self.reaper
    }

    /// Directory for this driver's active per-cell recording, when enabled.
    pub fn recording_dir(&self) -> Option<&std::path::Path> {
        self.recording_dir.as_deref()
    }

    /// Poll `list_windows` until a window of `pid` whose title contains
    /// `title_substr` appears (up to ~12s). Returns `(window_id, title)`.
    /// Replaces the per-file `find_harness_window` helper.
    pub fn find_window(&mut self, pid: i64, title_substr: &str) -> Option<(u64, String)> {
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            let r = self.call("list_windows", serde_json::json!({ "pid": pid }));
            if let Some(wins) = r.structured()["windows"].as_array() {
                for w in wins {
                    if w["pid"].as_i64() != Some(pid) {
                        continue;
                    }
                    let title = w["title"].as_str().unwrap_or("");
                    if title.contains(title_substr) {
                        return Some((
                            cua_driver_contract::window_id::window_id_from_json(&w["window_id"])?,
                            title.to_string(),
                        ));
                    }
                }
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    }

    /// The daemon's inventory of primitives, in the same envelope.
    pub fn list_raw(&mut self) -> Value {
        match self.exchange(DaemonRequest::new("list"), CALL_TIMEOUT) {
            Ok(list) => serde_json::json!({ "result": list.result }),
            Err(error) => serde_json::json!({ "error": error }),
        }
    }

    /// The reply as an MCP response envelope, for the rare assertion needing it.
    pub fn call_raw(&mut self, tool: &str, args: Value) -> Value {
        let recording = matches!(self.behavior_video, BehaviorVideo::Recording(_));
        let timeout = call_timeout(recording, tool, cfg!(target_os = "macos"));
        let args = crate::driver::with_full_window_state(tool, args);
        let request = serde_json::json!({
            "method": "tools/call", "params": { "name": tool, "arguments": args.clone() }
        });
        let call = DaemonRequest {
            name: Some(tool.to_owned()),
            args: Some(args),
            // A refusal then comes back as a tool result, as agents see it.
            observation_origin: Some(ToolObservationOrigin::McpProxy),
            ..DaemonRequest::new("call")
        };
        let response = match self.exchange(call, timeout) {
            Ok(DaemonResponse {
                ok: true, result, ..
            }) => serde_json::json!({ "result": result }),
            Ok(refused) => serde_json::json!({ "error": {
                "code": refused.exit_code, "message": refused.error
            }}),
            Err(error) => serde_json::json!({ "error": error }),
        };
        if let Some(dir) = &self.recording_dir {
            let mut row = serde_json::json!({"request": request, "response": response});
            elide_images(&mut row);
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("tool-calls.jsonl"))
                .expect("open tool transcript");
            writeln!(file, "{row}").expect("append tool transcript");
        }
        response
    }

    /// A connection that failed is replaced, with a new session, by the next
    /// call, so a timed-out action does not cost the recording of it.
    fn exchange(
        &mut self,
        request: DaemonRequest,
        timeout: Duration,
    ) -> Result<DaemonResponse, String> {
        let mut connection = match self.connection.take() {
            Some(connection) => connection,
            None => Connection::open(&self.socket, ConnectPolicy::STARTUP)?,
        };
        let response = connection.exchange(request, timeout)?;
        self.connection = Some(connection);
        Ok(response)
    }
}

fn elide_images(value: &mut Value) {
    use std::hash::{Hash, Hasher};
    match value {
        Value::Object(object) => {
            let image = object.get("type").and_then(Value::as_str) == Some("image");
            for (key, value) in object {
                if (image && key == "data") || key.contains("base64") {
                    if let Some(data) = value.as_str() {
                        let mut hash = std::collections::hash_map::DefaultHasher::new();
                        data.hash(&mut hash);
                        *value = serde_json::json!({"bytes": data.len(), "hash": format!("{:016x}", hash.finish())});
                        continue;
                    }
                }
                elide_images(value);
            }
        }
        Value::Array(array) => array.iter_mut().for_each(elide_images),
        _ => {}
    }
}

impl Drop for DaemonDriver {
    fn drop(&mut self) {
        let _ = self.stop_e2e_recording();
    }
}

fn recording_label(name: &str) -> String {
    let label: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '-'
            }
        })
        .collect();
    let label = label.trim_matches('-');
    if label.is_empty() {
        "unnamed-test".to_owned()
    } else {
        label.chars().take(96).collect()
    }
}

fn remaining_behavior_recording_time(elapsed: Duration) -> Duration {
    MIN_BEHAVIOR_RECORDING_DURATION.saturating_sub(elapsed)
}

impl Driver for DaemonDriver {
    fn call(&mut self, tool: &str, args: Value) -> ToolResponse {
        ToolResponse::from_mcp(self.call_raw(tool, args))
    }
}

impl BehaviorRecording for DaemonDriver {
    fn start_behavior_recording(&mut self) {
        DaemonDriver::start_behavior_recording(self);
    }
}

fn update_behavior_video_status(output_dir: &std::path::Path, status: &str) {
    let path = output_dir.join("trajectory.json");
    let Ok(bytes) = std::fs::read(&path) else {
        return;
    };
    let Ok(mut manifest) = serde_json::from_slice::<Value>(&bytes) else {
        return;
    };
    manifest["behavior_video"]["status"] = Value::String(status.to_owned());
    let timestamp_field = match status {
        "started" => Some("started_at_unix_ms"),
        "finalized" => Some("finalized_at_unix_ms"),
        "error" => Some("error_at_unix_ms"),
        _ => None,
    };
    if let Some(field) = timestamp_field {
        manifest["behavior_video"][field] = Value::from(unix_ms());
    }
    let _ = std::fs::write(
        path,
        serde_json::to_vec_pretty(&manifest).unwrap_or_default(),
    );
}

fn declare_accessibility_tree_disabled(output_dir: &std::path::Path) {
    let path = output_dir.join("trajectory.json");
    let Ok(bytes) = std::fs::read(&path) else {
        return;
    };
    let Ok(mut manifest) = serde_json::from_slice::<Value>(&bytes) else {
        return;
    };
    manifest["accessibility_tree"] = Value::String("disabled".to_owned());
    let _ = std::fs::write(
        path,
        serde_json::to_vec_pretty(&manifest).unwrap_or_default(),
    );
}

fn mark_behavior_video_baseline_ready(output_dir: &std::path::Path) {
    let path = output_dir.join("trajectory.json");
    let Ok(bytes) = std::fs::read(&path) else {
        return;
    };
    let Ok(mut manifest) = serde_json::from_slice::<Value>(&bytes) else {
        return;
    };
    manifest["behavior_video"]["baseline_ready_at_unix_ms"] = Value::from(unix_ms());
    let _ = std::fs::write(
        path,
        serde_json::to_vec_pretty(&manifest).unwrap_or_default(),
    );
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::{
        call_timeout, recording_label, remaining_behavior_recording_time,
        BROWSER_PREPARE_CALL_TIMEOUT, MACOS_RECORDED_CALL_TIMEOUT,
    };
    use crate::CALL_TIMEOUT;
    use std::time::Duration;

    #[test]
    fn only_ordinary_first_attempts_skip_encoding() {
        assert!(!super::needs_video(Some("retry"), "shared-click"));
        for label in [
            "environment-preflight",
            "window-agent-cursor-first-actions-video",
        ] {
            assert!(super::needs_video(Some("retry"), label));
        }
        for mode in [None, Some("always"), Some("typo")] {
            assert!(super::needs_video(mode, "shared-click"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn transcript_keeps_requests_elides_images_and_a_lost_reply_is_not_reused() {
        use super::*;
        use std::io::{BufRead as _, BufReader};
        let dir = tempfile::tempdir().unwrap();
        let sockets = crate::socket_tempdir().unwrap();
        let socket = sockets.path().join("d.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        // Each connection answers one call and closes on the next.
        let daemon = std::thread::spawn(move || {
            let mut calls = Vec::<Value>::new();
            for _ in 0..2 {
                let (stream, _) = listener.accept().unwrap();
                let mut writer = stream.try_clone().unwrap();
                let mut lines = BufReader::new(stream).lines();
                let begin: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
                assert_eq!(begin["method"], "session_begin");
                writeln!(writer, r#"{{"ok":true,"result":{{}}}}"#).unwrap();
                calls.push(serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap());
                let result = serde_json::json!({"ok":true, "result":{"content":[
                    {"type": "image", "data": "c2VjcmV0", "mimeType": "image/png"},
                    {"type": "text", "text": "unchanged"}],
                    "structuredContent": {"screenshot_base64": "c2VjcmV0", "count": 7}}});
                writeln!(writer, "{result}").unwrap();
                let _ = lines.next();
            }
            calls
        });
        let socket = socket.to_str().unwrap().to_owned();
        let mut driver = DaemonDriver::spawn_daemon_proxy_unrecorded(&socket).unwrap();
        driver.recording_dir = Some(dir.path().to_owned());
        driver.call_raw("get_window_state", serde_json::json!({"pid": 42}));
        let lost = driver.call_raw("click", serde_json::json!({"element_token": "fresh"}));
        assert!(lost["error"].as_str().unwrap().contains("connection lost"));
        driver.call_raw("list_apps", serde_json::json!({}));
        driver.recording_dir = None;
        drop(driver);
        let calls = daemon.join().unwrap();
        assert_eq!(calls[1]["name"], "list_apps");
        assert_ne!(calls[0]["session_id"], calls[1]["session_id"]);

        let text = std::fs::read_to_string(dir.path().join("tool-calls.jsonl")).unwrap();
        let rows: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            rows[1]["request"]["params"]["arguments"]["element_token"],
            "fresh"
        );
        assert_eq!(rows[1]["response"], lost);
        assert!(!text.contains("c2VjcmV0"));
        let result = &rows[0]["response"]["result"];
        assert_eq!(result["content"][0]["data"]["bytes"], 8);
        assert!(result["content"][0]["data"]["hash"].is_string());
        assert_eq!(result["content"][1]["text"], "unchanged");
        assert_eq!(result["structuredContent"]["count"], 7);
    }

    #[test]
    fn recording_label_is_artifact_safe() {
        assert_eq!(
            recording_label("module::test name/windows"),
            "module--test-name-windows"
        );
        assert_eq!(recording_label("///"), "unnamed-test");
    }

    #[test]
    fn short_behavior_recordings_receive_a_settle_interval() {
        assert_eq!(
            remaining_behavior_recording_time(Duration::from_millis(300)),
            Duration::from_millis(450)
        );
        assert!(remaining_behavior_recording_time(Duration::from_millis(750)).is_zero());
        assert!(remaining_behavior_recording_time(Duration::from_secs(2)).is_zero());
    }

    #[test]
    fn ordinary_calls_keep_the_base_timeout() {
        assert_eq!(call_timeout(false, "click", true), CALL_TIMEOUT);
    }

    #[test]
    fn recorded_macos_calls_allow_two_evidence_captures() {
        assert_eq!(
            call_timeout(true, "click", true),
            MACOS_RECORDED_CALL_TIMEOUT
        );
    }

    #[test]
    fn browser_prepare_outlasts_the_drivers_own_launch_wait() {
        for is_macos in [false, true] {
            for recording in [false, true] {
                assert_eq!(
                    call_timeout(recording, "browser_prepare", is_macos),
                    BROWSER_PREPARE_CALL_TIMEOUT
                );
            }
        }
        assert!(BROWSER_PREPARE_CALL_TIMEOUT > Duration::from_secs(30 + 10));
    }

    #[test]
    fn recording_controls_keep_the_base_timeout() {
        assert_eq!(call_timeout(true, "start_recording", true), CALL_TIMEOUT);
        assert_eq!(call_timeout(true, "stop_recording", true), CALL_TIMEOUT);
        assert_eq!(
            call_timeout(true, "get_recording_state", true),
            CALL_TIMEOUT
        );
    }

    #[test]
    fn non_macos_calls_keep_the_base_timeout_during_recording() {
        assert_eq!(call_timeout(true, "click", false), CALL_TIMEOUT);
    }

    #[cfg(target_os = "macos")]
    const PROXY_CHILD_ENV: &str = "CUA_TESTKIT_PROXY_CHILD";

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn macos_proxy_child() {
        if std::env::var_os(PROXY_CHILD_ENV).is_some() {
            assert!(super::DaemonDriver::spawn_macos_daemon_proxy_named("child").is_none());
        }
    }

    #[cfg(target_os = "macos")]
    fn run_proxy_child(socket: &std::path::Path) -> String {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "daemon_driver::tests::macos_proxy_child",
                "--exact",
                "--ignored",
                "--nocapture",
            ])
            .env(PROXY_CHILD_ENV, "1")
            .env("CUA_E2E_MACOS_DAEMON_SOCKET", socket)
            .env("CUA_TEST_DRIVER_BIN", socket.with_extension("missing-bin"))
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("running 1 test"));
        String::from_utf8_lossy(&out.stderr).into_owned()
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_proxy_with_missing_socket_prints_install_hint() {
        let dir = std::env::temp_dir().join(format!("cua-proxy-miss-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("d.sock");
        let stderr = run_proxy_child(&socket);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(stderr.contains(&format!("not listening at {}", socket.display())));
        assert!(stderr.contains("./scripts/install-local.sh"));
        assert!(stderr.contains("cua-driver permissions grant"));
    }
}

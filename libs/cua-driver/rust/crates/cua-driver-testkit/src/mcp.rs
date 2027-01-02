// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! MCP transport: one long-lived `cua-driver` server over stdio JSON-RPC.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::daemon::TestDaemon;
use crate::driver::{BehaviorRecording, Driver};
use crate::paths::{driver_binary, ensure_driver_binary};
use crate::reaper::{spawn_in_job, ChildReaper};
use crate::response::ToolResponse;
use crate::CALL_TIMEOUT;

/// A spawned cua-driver MCP server. State (e.g. `set_config`) persists for the
/// lifetime of this one connection — which is why config-scope tests drive a
/// single `McpDriver`. The server (and any apps spawned through [`reaper`]) are
/// reaped when this value drops.
///
/// [`reaper`]: McpDriver::reaper
pub struct McpDriver {
    child: Option<Child>,
    exit_status: Option<ExitStatus>,
    reaper: ChildReaper,
    _daemon: Option<TestDaemon>,
    socket: String,
    stdin: ChildStdin,
    rx: Receiver<String>,
    stderr: StderrTail,
    next_id: u32,
    recording_dir: Option<PathBuf>,
    recording_state_timeout_ms: Option<u64>,
    behavior_video: BehaviorVideo,
    record_video: bool,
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
const STDERR_TAIL_LIMIT: usize = 16 * 1024;
const EXIT_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
const FIND_WINDOW_TIMEOUT: Duration = Duration::from_secs(12);
const FIND_WINDOW_POLL_INTERVAL: Duration = Duration::from_millis(150);

struct StderrState {
    bytes: VecDeque<u8>,
    truncated: bool,
    eof: bool,
}

struct StderrTail {
    shared: Arc<(Mutex<StderrState>, Condvar)>,
}

impl StderrTail {
    #[cfg(all(test, unix))]
    fn empty() -> Self {
        Self {
            shared: Arc::new((
                Mutex::new(StderrState {
                    bytes: VecDeque::new(),
                    truncated: false,
                    eof: true,
                }),
                Condvar::new(),
            )),
        }
    }

    fn spawn<R: Read + Send + 'static>(reader: R, tee_to_stderr: bool) -> Self {
        Self::spawn_with_limit(reader, STDERR_TAIL_LIMIT, tee_to_stderr)
    }

    fn spawn_with_limit<R: Read + Send + 'static>(
        mut reader: R,
        limit: usize,
        tee_to_stderr: bool,
    ) -> Self {
        let shared = Arc::new((
            Mutex::new(StderrState {
                bytes: VecDeque::new(),
                truncated: false,
                eof: false,
            }),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let chunk = &buf[..n];
                        {
                            let (lock, _) = &*worker_shared;
                            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                            push_tail_bytes(&mut state, chunk, limit);
                        }
                        if tee_to_stderr {
                            let _ = std::io::stderr().write_all(chunk);
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let (lock, cvar) = &*worker_shared;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            state.eof = true;
            cvar.notify_all();
        });
        Self { shared }
    }

    fn snapshot(&self, wait_for_eof: Duration) -> (String, bool) {
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !state.eof && !wait_for_eof.is_zero() {
            let deadline = Instant::now() + wait_for_eof;
            while !state.eof {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                if remaining.is_zero() {
                    break;
                }
                let (guard, result) = cvar
                    .wait_timeout(state, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                state = guard;
                if result.timed_out() {
                    break;
                }
            }
        }
        let truncated = state.truncated;
        let bytes: Vec<u8> = state.bytes.iter().copied().collect();
        drop(state);
        (decode_tail_utf8(&bytes, truncated), truncated)
    }
}

fn push_tail_bytes(state: &mut StderrState, chunk: &[u8], limit: usize) {
    if limit == 0 {
        if !chunk.is_empty() {
            state.truncated = true;
        }
        return;
    }
    if chunk.len() >= limit {
        if !state.bytes.is_empty() || chunk.len() > limit {
            state.truncated = true;
        }
        state.bytes.clear();
        state.bytes.extend(&chunk[chunk.len() - limit..]);
        return;
    }
    let overflow = (state.bytes.len() + chunk.len()).saturating_sub(limit);
    if overflow > 0 {
        state.truncated = true;
        state.bytes.drain(..overflow);
    }
    state.bytes.extend(chunk);
}

fn decode_tail_utf8(bytes: &[u8], truncated: bool) -> String {
    let mut start = 0;
    if truncated {
        // Dropping bytes from the front can split a multi-byte UTF-8 sequence.
        while start < bytes.len() && start < 3 && (bytes[start] & 0b1100_0000) == 0b1000_0000 {
            start += 1;
        }
    }
    String::from_utf8_lossy(&bytes[start..]).trim().to_owned()
}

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

impl McpDriver {
    /// Spawn the driver, start the stdout reader thread, and `initialize`.
    /// Returns `None` (with a skip message) if the binary isn't built — the
    /// caller's test should early-return so an un-built binary skips, not fails.
    /// `CUA_TEST_REQUIRE_DRIVER_BIN=1` makes a missing binary panic instead.
    /// Panics with exit status and captured stderr if the child exits or fails
    /// to answer `initialize`.
    pub fn spawn() -> Option<Self> {
        Self::spawn_internal(&[], &[], None, false, true)
    }

    /// Spawn through the exact binary selected by the caller.
    pub fn spawn_with_binary(bin: impl Into<PathBuf>) -> Option<Self> {
        Self::spawn_internal_with_binary(bin.into(), &[], &[], None, false, true)
    }

    /// Spawn the driver with a stable recording label for artifact naming.
    pub fn spawn_named(recording_label: &str) -> Option<Self> {
        Self::spawn_internal(&[], &[], Some(recording_label), false, true)
    }

    /// Spawn the driver without allocating behavior artifacts, for a test
    /// whose oracle is the driver's first accessibility snapshot: a
    /// behavioral recording walks the tree on its own turns before the test
    /// could take that snapshot.
    pub fn spawn_unrecorded() -> Option<Self> {
        Self::spawn_internal(&[], &[], None, false, false)
    }

    /// Spawn a named driver with the native cursor overlay enabled.
    ///
    /// Most testkit daemons disable the overlay so unrelated behavior tests
    /// cannot paint over their own pixel oracles. Cursor-specific E2E tests
    /// opt in through this constructor.
    pub fn spawn_named_with_overlay(recording_label: &str) -> Option<Self> {
        Self::spawn_internal(&[], &[], Some(recording_label), true, true)
    }

    /// Spawn a named driver with environment variables scoped to this child.
    pub fn spawn_named_with_env(recording_label: &str, env: &[(&str, &str)]) -> Option<Self> {
        Self::spawn_internal(env, &[], Some(recording_label), false, true)
    }

    /// Spawn a named overlay-enabled driver with environment variables scoped
    /// to this child.
    pub fn spawn_named_with_overlay_and_env(
        recording_label: &str,
        env: &[(&str, &str)],
    ) -> Option<Self> {
        Self::spawn_internal(env, &[], Some(recording_label), true, true)
    }

    /// Spawn a transport proxy through an already-running installed daemon.
    pub fn spawn_daemon_proxy_named(socket: &str, recording_label: &str) -> Option<Self> {
        if !daemon_socket_is_reachable(socket) {
            let hint = if cfg!(target_os = "macos") {
                " — run `./scripts/install-local.sh` and `cua-driver permissions grant`;"
            } else {
                " —"
            };
            eprintln!("[testkit] CuaDriver daemon not listening at {socket}{hint} skipping");
            return None;
        }
        Self::spawn_internal(
            &[],
            &["mcp", "--legacy-mcp", "--socket", socket],
            Some(recording_label),
            false,
            true,
        )
    }

    /// Spawn an installed-daemon proxy without allocating behavior artifacts.
    /// Used for post-restart continuity checks after the visible trajectory has
    /// already been captured by the same test case.
    pub fn spawn_daemon_proxy_unrecorded(socket: &str) -> Option<Self> {
        if !daemon_socket_is_reachable(socket) {
            eprintln!("[testkit] CuaDriver daemon not listening at {socket} — skipping");
            return None;
        }
        Self::spawn_internal(
            &[],
            &["mcp", "--legacy-mcp", "--socket", socket],
            None,
            false,
            false,
        )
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
        Self::spawn_internal(env, &[], None, false, true)
    }

    fn spawn_internal(
        env: &[(&str, &str)],
        args: &[&str],
        recording_label: Option<&str>,
        overlay_enabled: bool,
        prepare_recording: bool,
    ) -> Option<Self> {
        Self::spawn_internal_with_binary(
            driver_binary(),
            env,
            args,
            recording_label,
            overlay_enabled,
            prepare_recording,
        )
    }

    fn spawn_internal_with_binary(
        bin: PathBuf,
        env: &[(&str, &str)],
        args: &[&str],
        recording_label: Option<&str>,
        overlay_enabled: bool,
        prepare_recording: bool,
    ) -> Option<Self> {
        let mut daemon_env = env.to_vec();
        let e2e_unrestricted = std::env::var_os("CUA_E2E_UNRESTRICTED_GUI").is_some();
        let caller_selected_mode = daemon_env
            .iter()
            .any(|(name, _)| *name == "CUA_DRIVER_PERMISSION_MODE");
        if args.is_empty() && e2e_unrestricted && !caller_selected_mode {
            // Canonical GUI behavior runners execute in disposable desktops
            // and opt into this testkit-only switch. Translate it at the
            // daemon boundary so unrelated SDK/runtime tests in the same
            // runner do not inherit product authorization variables.
            daemon_env.extend([
                ("CUA_DRIVER_PERMISSION_MODE", "unrestricted"),
                ("CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS", "1"),
            ]);
        }
        if !ensure_driver_binary(&bin) {
            return None;
        }

        let mut reaper = ChildReaper::new();
        let daemon = if args.is_empty() {
            // Environment that changes tool behavior belongs on the daemon,
            // because the stdio process is now only a transport proxy.
            Some(if overlay_enabled {
                TestDaemon::spawn_with_overlay(&bin, &mut reaper, &daemon_env)?
            } else {
                TestDaemon::spawn(&bin, &mut reaper, &daemon_env)?
            })
        } else {
            None
        };
        let socket = daemon
            .as_ref()
            .map(|daemon| daemon.socket.clone())
            .or_else(|| {
                args.windows(2)
                    .find(|pair| pair[0] == "--socket")
                    .map(|pair| pair[1].to_owned())
            })?;
        let tee_stderr = std::env::var_os("CUA_TEST_DRIVER_STDERR").is_some();
        let mut cmd = Command::new(&bin);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Product telemetry is default-on, but behavior harnesses should
            // remain deterministic and must not send CI traffic to PostHog.
            // A test that exercises telemetry can explicitly override this
            // through `spawn_with_env` / `spawn_named_with_env` below.
            .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false");
        if let Some(daemon) = &daemon {
            cmd.args(["mcp", "--legacy-mcp", "--socket", &daemon.socket]);
            daemon.apply_state_root(&mut cmd);
        } else {
            // Proxies to an externally owned daemon deliberately keep the
            // host's per-user state; the external daemon owns that state.
            cmd.args(args);
        }
        crate::host_state::apply_env(&mut cmd, None, &daemon_env);
        let mut driver = spawn_in_job(&mut cmd)
            .inspect_err(|e| eprintln!("[testkit] driver spawn failed: {e}"))
            .ok()?;
        let stdin = driver.stdin.take().unwrap();
        let stdout = driver.stdout.take().unwrap();
        let stderr = StderrTail::spawn(driver.stderr.take().unwrap(), tee_stderr);

        let (tx, rx) = channel::<String>();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(line.trim().to_string()).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        let mut d = McpDriver {
            child: Some(driver),
            exit_status: None,
            reaper,
            _daemon: daemon,
            socket,
            stdin,
            rx,
            stderr,
            next_id: 2,
            recording_dir: None,
            recording_state_timeout_ms: None,
            behavior_video: BehaviorVideo::NotStarted,
            record_video: true,
        };
        d.initialize();
        if prepare_recording {
            d.prepare_e2e_recording(recording_label);
        }
        Some(d)
    }

    /// macOS GUI harness tests need the installed, TCC-authorized daemon path.
    ///
    /// A raw `target/debug/cua-driver` MCP process initializes AppKit for the
    /// cursor overlay and can lose Screen Recording-attributed window titles even
    /// when the shell's one-shot `cua-driver call` path can see them. The installed
    /// daemon is the product path agents use, so ignored GUI tests proxy through an
    /// already-running daemon and skip with a clear note when it is absent.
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

    fn initialize(&mut self) {
        self.initialize_with_timeout(CALL_TIMEOUT);
    }

    fn initialize_with_timeout(&mut self, timeout: Duration) {
        self.send(serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}
        }));
        match self.rx.recv_timeout(timeout) {
            Ok(line) => {
                if let Ok(value) = serde_json::from_str::<Value>(&line) {
                    if value.get("error").is_some_and(|error| !error.is_null()) {
                        panic!("MCP initialize returned error: {line}");
                    }
                }
            }
            Err(error) => {
                let message = self.recv_error_message("initialize", timeout, error);
                panic!("MCP {message}");
            }
        }
    }

    fn wait_exit_status(&mut self, timeout: Duration) -> Option<ExitStatus> {
        if self.exit_status.is_some() {
            return self.exit_status;
        }
        let child = self.child.as_mut()?;
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.exit_status = Some(status);
                    return Some(status);
                }
                Ok(None) => {
                    let remaining = deadline.checked_duration_since(Instant::now())?;
                    if remaining.is_zero() {
                        return None;
                    }
                    std::thread::sleep(remaining.min(Duration::from_millis(10)));
                }
                Err(_) => return None,
            }
        }
    }

    fn recv_error_message(
        &mut self,
        operation: &str,
        timeout: Duration,
        error: RecvTimeoutError,
    ) -> String {
        let (base, (stderr_tail, truncated)) = match error {
            RecvTimeoutError::Timeout => (
                timeout_error_message(operation, timeout),
                self.stderr.snapshot(Duration::ZERO),
            ),
            RecvTimeoutError::Disconnected => {
                let status = self.wait_exit_status(EXIT_DRAIN_TIMEOUT);
                let base = match status {
                    Some(status) => format!("driver exited ({status}) during {operation}"),
                    None => format!(
                        "driver transport disconnected during {operation} (process still running)"
                    ),
                };
                let stderr_wait = if status.is_some() {
                    EXIT_DRAIN_TIMEOUT
                } else {
                    Duration::from_millis(50)
                };
                (base, self.stderr.snapshot(stderr_wait))
            }
        };
        if stderr_tail.is_empty() {
            base
        } else if truncated {
            format!("{base}; stderr (last {STDERR_TAIL_LIMIT} bytes): {stderr_tail}")
        } else {
            format!("{base}; stderr: {stderr_tail}")
        }
    }

    fn send(&mut self, req: Value) {
        let _ = writeln!(self.stdin, "{}", serde_json::to_string(&req).unwrap());
        let _ = self.stdin.flush();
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
    /// `title_substr` appears (up to ~12s). Returns `(window_id, title)`, or
    /// `None` if enumeration succeeded without matching before the deadline.
    /// Panics immediately if `list_windows` returns a tool or transport error.
    /// Replaces the per-file `find_harness_window` helper.
    pub fn find_window(&mut self, pid: i64, title_substr: &str) -> Option<(u64, String)> {
        self.find_window_within(pid, title_substr, FIND_WINDOW_TIMEOUT)
    }

    fn find_window_within(
        &mut self,
        pid: i64,
        title_substr: &str,
        timeout: Duration,
    ) -> Option<(u64, String)> {
        let deadline = Instant::now() + timeout;
        loop {
            let r = self.call("list_windows", serde_json::json!({ "pid": pid }));
            if r.is_error() {
                let detail = if r.text().is_empty() {
                    r.raw.to_string()
                } else {
                    r.text().to_owned()
                };
                panic!(
                    "list_windows failed while waiting for window of pid {pid} matching {title_substr:?}: {detail}"
                );
            }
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
            let remaining = deadline.checked_duration_since(Instant::now())?;
            if remaining.is_zero() {
                return None;
            }
            std::thread::sleep(remaining.min(FIND_WINDOW_POLL_INTERVAL));
        }
    }

    /// Raw JSON-RPC response envelope, for the rare assertion needing it.
    pub fn call_raw(&mut self, tool: &str, args: Value) -> Value {
        let recording = matches!(self.behavior_video, BehaviorVideo::Recording(_));
        let timeout = call_timeout(recording, tool, cfg!(target_os = "macos"));
        self.call_raw_with_timeout(tool, args, timeout)
    }

    fn call_raw_with_timeout(&mut self, tool: &str, args: Value, timeout: Duration) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let args = crate::driver::with_full_window_state(tool, args);
        let request = serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": tool, "arguments": args }
        });
        self.send(request.clone());
        let response = match self.rx.recv_timeout(timeout) {
            Ok(line) => serde_json::from_str(&line)
                .unwrap_or_else(|_| serde_json::json!({ "error": format!("bad json: {line}") })),
            Err(error) => serde_json::json!({
                "error": self.recv_error_message(tool, timeout, error)
            }),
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

#[cfg(unix)]
fn daemon_socket_is_reachable(socket: &str) -> bool {
    std::os::unix::net::UnixStream::connect(socket).is_ok()
}

#[cfg(windows)]
fn daemon_socket_is_reachable(socket: &str) -> bool {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn WaitNamedPipeW(lp_named_pipe_name: *const u16, timeout_ms: u32) -> i32;
    }

    let wide: Vec<u16> = std::ffi::OsStr::new(socket)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // NMPWAIT_NOWAIT == 1. Unlike opening the path, this does not consume the
    // daemon's available named-pipe instance before the MCP proxy connects.
    unsafe { WaitNamedPipeW(wide.as_ptr(), 1) != 0 }
}

impl Drop for McpDriver {
    fn drop(&mut self) {
        struct ReapOnDrop<'a>(&'a mut McpDriver);
        impl Drop for ReapOnDrop<'_> {
            fn drop(&mut self) {
                if let Some(child) = self.0.child.take() {
                    self.0.reaper.push(child);
                }
            }
        }
        let guard = ReapOnDrop(self);
        let _ = guard.0.stop_e2e_recording();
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

impl Driver for McpDriver {
    fn call(&mut self, tool: &str, args: Value) -> ToolResponse {
        ToolResponse::from_mcp(self.call_raw(tool, args))
    }
}

impl BehaviorRecording for McpDriver {
    fn start_behavior_recording(&mut self) {
        McpDriver::start_behavior_recording(self);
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
    fn transcript_retains_timeout_request_and_elides_images() {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let mut command = Command::new("sh");
        command
            .args(["-c", "read line; sleep 5"])
            .stdin(Stdio::piped());
        let mut child = spawn_in_job(&mut command).unwrap();
        let stdin = child.stdin.take().unwrap();
        let reaper = ChildReaper::new();
        let (tx, rx) = channel();
        let mut driver = McpDriver {
            child: Some(child),
            exit_status: None,
            reaper,
            _daemon: None,
            socket: String::new(),
            stdin,
            rx,
            stderr: StderrTail::empty(),
            next_id: 2,
            recording_dir: Some(dir.path().to_owned()),
            recording_state_timeout_ms: None,
            behavior_video: BehaviorVideo::NotStarted,
            record_video: true,
        };
        tx.send(
            serde_json::json!({"result": {"content": [
            {"type": "image", "data": "c2VjcmV0", "mimeType": "image/png"},
            {"type": "text", "text": "unchanged"}],
            "structuredContent": {"screenshot_base64": "c2VjcmV0", "count": 7}}})
            .to_string(),
        )
        .unwrap();
        driver.call_raw("get_window_state", serde_json::json!({"pid": 42}));
        let response = driver.call_raw_with_timeout(
            "click",
            serde_json::json!({"element_token": "fresh"}),
            Duration::from_millis(20),
        );
        drop(tx);
        let disconnected = driver.call_raw("click", serde_json::json!({"element_token": "eof"}));
        let text = std::fs::read_to_string(dir.path().join("tool-calls.jsonl")).unwrap();
        let rows: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            rows[1]["request"]["params"]["arguments"]["element_token"],
            "fresh"
        );
        assert_eq!(rows[1]["response"], response);
        assert!(response["error"].as_str().unwrap().contains("TIMEOUT"));
        assert_eq!(rows[2]["response"], disconnected);
        let disconnect_err = disconnected["error"].as_str().unwrap();
        assert!(disconnect_err.contains("disconnected"), "{disconnect_err}");
        assert!(!disconnect_err.contains("TIMEOUT"), "{disconnect_err}");
        assert!(!text.contains("c2VjcmV0"));
        assert_eq!(
            rows[0]["response"]["result"]["content"][0]["data"]["bytes"],
            8
        );
        assert!(rows[0]["response"]["result"]["content"][0]["data"]["hash"].is_string());
        assert_eq!(
            rows[0]["response"]["result"]["content"][1]["text"],
            "unchanged"
        );
        assert_eq!(
            rows[0]["response"]["result"]["structuredContent"]["count"],
            7
        );
        driver.recording_dir = None;
    }

    #[cfg(unix)]
    fn spawn_stub_driver(script: &str, env: &[(&str, &str)]) -> super::McpDriver {
        super::McpDriver::spawn_internal_with_binary(
            std::path::PathBuf::from("/bin/sh"),
            env,
            &["-c", script, "stub", "--socket", "stub.sock"],
            None,
            false,
            false,
        )
        .expect("spawn stub MCP driver")
    }

    #[cfg(unix)]
    fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
        if let Some(text) = payload.downcast_ref::<String>() {
            text.clone()
        } else if let Some(text) = payload.downcast_ref::<&str>() {
            (*text).to_owned()
        } else {
            String::new()
        }
    }

    #[cfg(unix)]
    #[test]
    fn initialize_fails_fast_with_stderr_when_driver_exits_early() {
        let started = std::time::Instant::now();
        let outcome = std::panic::catch_unwind(|| {
            let _ = spawn_stub_driver(
                "printf 'incompatible daemon: client 0.87.0 != daemon 0.86.0\\n' >&2; exit 1",
                &[],
            );
        });
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "initialize wait took too long: {:?}",
            started.elapsed()
        );
        let message = panic_message(outcome.expect_err("expected initialize to panic"));
        assert!(message.contains("initialize"), "{message}");
        assert!(message.contains("exit"), "{message}");
        assert!(message.contains('1'), "{message}");
        assert!(
            message.contains("incompatible daemon: client 0.87.0 != daemon 0.86.0"),
            "{message}"
        );
        assert!(!message.contains("TIMEOUT"), "{message}");
        assert!(!message.contains("window not found"), "{message}");
    }

    #[cfg(unix)]
    #[test]
    fn call_raw_and_find_window_fail_fast_with_stderr_on_disconnect() {
        let script = "\
IFS= read -r _
printf '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\\n'
IFS= read -r _
printf 'incompatible daemon: client 0.87.0 != daemon 0.86.0\\n' >&2
exit 1";

        let mut driver = spawn_stub_driver(script, &[]);
        let started = std::time::Instant::now();
        let response = driver.call_raw("list_windows", serde_json::json!({ "pid": 1 }));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "call_raw took too long on dead transport: {:?}",
            started.elapsed()
        );
        let error = response["error"].as_str().expect("error string");
        assert!(error.contains("driver exited"), "{error}");
        assert!(error.contains('1'), "{error}");
        assert!(error.contains("list_windows"), "{error}");
        assert!(
            error.contains("incompatible daemon: client 0.87.0 != daemon 0.86.0"),
            "{error}"
        );
        assert!(!error.contains("TIMEOUT"), "{error}");

        let mut driver = spawn_stub_driver(script, &[]);
        let started = std::time::Instant::now();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            driver.find_window(1, "CuaTestHarness AppKit")
        }));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "find_window must not poll 12s on dead transport: {:?}",
            started.elapsed()
        );
        let message = panic_message(outcome.expect_err("expected find_window to panic"));
        assert!(
            message.contains("incompatible daemon: client 0.87.0 != daemon 0.86.0"),
            "{message}"
        );
        assert!(!message.contains("TIMEOUT"), "{message}");
        assert!(!message.contains("window not found"), "{message}");

        let tool_error_script = "\
IFS= read -r _
printf '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\\n'
IFS= read -r _
printf '{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"isError\":true,\"content\":[{\"type\":\"text\",\"text\":\"permission denied\"}]}}\\n'
sleep 5";
        let mut driver = spawn_stub_driver(tool_error_script, &[]);
        let started = std::time::Instant::now();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            driver.find_window(1, "CuaTestHarness AppKit")
        }));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "find_window must not poll 12s on tool error: {:?}",
            started.elapsed()
        );
        let message = panic_message(outcome.expect_err("expected find_window to panic"));
        assert!(message.contains("permission denied"), "{message}");
    }

    #[cfg(unix)]
    #[test]
    fn find_window_polls_empty_list_until_deadline_or_match() {
        let dir = tempfile::tempdir().unwrap();
        let count_path = dir.path().join("polls.txt");
        let count_str = count_path.to_str().unwrap();
        let empty_script = "\
IFS= read -r _
printf '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\\n'
while IFS= read -r _; do
    printf 'x' >> \"$COUNT_FILE\"
    printf '{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"structuredContent\":{\"windows\":[]}}}\\n'
done";
        let mut driver = spawn_stub_driver(empty_script, &[("COUNT_FILE", count_str)]);
        let started = std::time::Instant::now();
        let found = driver.find_window_within(42, "NeverAppears", Duration::from_millis(400));
        assert_eq!(found, None);
        assert!(
            started.elapsed() >= Duration::from_millis(350),
            "find_window returned before deadline: {:?}",
            started.elapsed()
        );
        let polls = std::fs::read(&count_path).unwrap().len();
        assert!(polls >= 2, "expected repeated polling, got {polls} poll(s)");

        let appear_script = "\
IFS= read -r _
printf '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\\n'
IFS= read -r _
printf '{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"structuredContent\":{\"windows\":[]}}}\\n'
IFS= read -r _
printf '{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"structuredContent\":{\"windows\":[{\"pid\":42,\"window_id\":7,\"title\":\"Ready Window\"}]}}}\\n'";
        let mut driver = spawn_stub_driver(appear_script, &[]);
        let found = driver.find_window_within(42, "Ready", Duration::from_secs(2));
        assert_eq!(found, Some((7, "Ready Window".to_owned())));
    }

    #[cfg(unix)]
    #[test]
    fn bounded_stderr_capture_drains_large_output_without_deadlock() {
        let script = "\
IFS= read -r _
printf '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\\n'
IFS= read -r _
head -c 131072 /dev/zero | tr '\\0' 'x' >&2
printf '\\nTAIL_SENTINEL_3843\\n' >&2
exit 1";
        let mut driver = spawn_stub_driver(script, &[]);
        let started = std::time::Instant::now();
        let response = driver.call_raw("list_windows", serde_json::json!({ "pid": 1 }));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "large stderr output stalled drain: {:?}",
            started.elapsed()
        );
        let error = response["error"].as_str().expect("error string");
        assert!(error.contains("TAIL_SENTINEL_3843"), "{error}");
        assert!(
            error.contains(&super::STDERR_TAIL_LIMIT.to_string()),
            "{error}"
        );
        assert!(!error.contains("TIMEOUT"), "{error}");
        assert!(
            error.len() <= super::STDERR_TAIL_LIMIT + 512,
            "stderr tail was not bounded: len={}",
            error.len()
        );
    }

    #[test]
    fn stderr_tail_truncates_cleanly_at_utf8_boundary() {
        let mut state = super::StderrState {
            bytes: std::collections::VecDeque::new(),
            truncated: false,
            eof: true,
        };
        // Each CJK char is 3 UTF-8 bytes; limit 5 keeps one trailing continuation
        // byte from the first character plus the remaining 4 bytes ("中a").
        super::push_tail_bytes(&mut state, "中中a".as_bytes(), 5);
        assert!(state.truncated);
        let bytes: Vec<u8> = state.bytes.iter().copied().collect();
        let decoded = super::decode_tail_utf8(&bytes, state.truncated);
        assert_eq!(decoded, "中a");
        assert!(!decoded.contains('\u{FFFD}'));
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
            assert!(super::McpDriver::spawn_macos_daemon_proxy_named("child").is_none());
        }
    }

    #[cfg(target_os = "macos")]
    fn run_proxy_child(socket: &std::path::Path) -> String {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "mcp::tests::macos_proxy_child",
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

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_proxy_with_reachable_socket_probes_once() {
        let dir = crate::socket_tempdir().unwrap();
        let socket = dir.path().join("d.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stderr = run_proxy_child(&socket);
        let mut probes = 0;
        while listener.accept().is_ok() {
            probes += 1;
        }
        assert_eq!(probes, 1);
        assert!(!stderr.contains("not listening"));
    }
}

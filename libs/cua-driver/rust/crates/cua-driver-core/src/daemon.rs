// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Shared Cua Driver daemon wire protocol and synchronous client.
//!
//! The daemon, CLI, MCP proxy, and imported SDK all use these exact request,
//! response, probing, timeout, and framing rules. Keeping them outside the
//! binary crate prevents language bindings from growing an independent
//! implementation of the native transport.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Versioned identity returned by the daemon before an imported SDK or an MCP
/// proxy is allowed to treat an endpoint as ready.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonMetadata {
    pub driver_version: String,
    pub contract_version: String,
    pub tools_list_schema_version: String,
    pub capability_version: String,
    pub mcp_protocol_version: String,
    pub pid: u32,
    pub embedded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_bundle_id: Option<String>,
    /// The daemon answers, but refuses every tool call with
    /// `permissions_pending` until the macOS grants arrive. Older daemons
    /// omit it.
    #[serde(default)]
    pub permissions_pending: bool,
    /// Whether the macOS startup capture warm-up has completed a real frame in
    /// this daemon process. Omitted on older daemons and other platforms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_ready: Option<bool>,
    /// Short machine-readable reason when `capture_ready` is `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_ready_reason: Option<String>,
    /// Duration of the startup capture warm-up probe in milliseconds, when run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_warmup_ms: Option<u64>,
    /// Whether this daemon accepts an optional `display_frame_path` on
    /// `get_window_state` calls pointing at a verified, pre-captured display
    /// PNG beneath the socket directory. Omitted on default sockets, other
    /// platforms, and older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_frame_handoff: Option<bool>,
    /// Highest `display_frame_info` version this daemon reuses alongside
    /// `display_frame_path`. Present only when `display_frame_handoff` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_frame_info_version: Option<u32>,
    /// Whether this daemon accepts an optional `window_frame_path` on
    /// `get_window_state` calls pointing at a verified, pre-captured window
    /// PNG beneath the socket directory. Present only when
    /// `display_frame_handoff` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_frame_handoff: Option<bool>,
    /// Highest `window_frame_info` version this daemon accepts alongside
    /// `window_frame_path`. Present only when `window_frame_handoff` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_frame_info_version: Option<u32>,
}

pub fn current_daemon_metadata() -> DaemonMetadata {
    DaemonMetadata {
        driver_version: env!("CARGO_PKG_VERSION").to_owned(),
        contract_version: cua_driver_contract::CONTRACT_VERSION.to_owned(),
        tools_list_schema_version: cua_driver_contract::TOOLS_LIST_SCHEMA_VERSION.to_owned(),
        capability_version: cua_driver_contract::CAPABILITY_VERSION.to_owned(),
        mcp_protocol_version: cua_driver_contract::MCP_PROTOCOL_VERSION.to_owned(),
        pid: std::process::id(),
        embedded: crate::embedded_mode(),
        host_bundle_id: std::env::var(crate::HOST_BUNDLE_ID_ENV)
            .ok()
            .filter(|value| !value.is_empty()),
        permissions_pending: false,
        capture_ready: None,
        capture_ready_reason: None,
        capture_warmup_ms: None,
        display_frame_handoff: None,
        display_frame_info_version: None,
        window_frame_handoff: None,
        window_frame_info_version: None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolObservationOrigin {
    McpProxy,
    Direct,
}

/// Closed, content-free identity for a direct daemon client. This is carried
/// separately from `observation_origin` so older daemons safely ignore the
/// additive field instead of rejecting a newer enum variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonClientKind {
    Cli,
    PythonSdk,
    TypescriptSdk,
    Unknown,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DaemonRequest {
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<serde_json::Value>,
    /// Transport-owned connection identity. Public session identity remains
    /// in `args.session`; callers must not use this field to select policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Bounded internal routing metadata for exactly-once completion
    /// observation. Older peers ignore this additive field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_origin: Option<ToolObservationOrigin>,
    /// Privacy-bounded direct-client identity used only for aggregate product
    /// telemetry. Raw package names, application names, and host identifiers
    /// are never accepted here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_kind: Option<DaemonClientKind>,
    /// Optional path to a caller-staged, pre-captured main-display PNG for a
    /// `get_window_state` call. Ignored unless the daemon explicitly enables
    /// display-frame handoff on a custom socket and the file passes ownership,
    /// containment, and window-eligibility checks. Older peers ignore this
    /// additive field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_frame_path: Option<String>,
    /// Optional display geometry and on-screen window list captured together
    /// with the frame at `display_frame_path` (see
    /// [`crate::display_frame_info::DisplayFrameInfo`]). Kept as raw JSON so a
    /// malformed value never fails the request: it is validated only when a
    /// display frame is accepted, and ignored otherwise. Older peers ignore
    /// this additive field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_frame_info: Option<serde_json::Value>,
    /// Optional path to a caller-staged, pre-captured single-window PNG from a
    /// trusted caller that already captures the desktop, for a
    /// `get_window_state` call. Ignored unless the daemon explicitly enables
    /// display-frame handoff on a custom socket and the file passes ownership,
    /// containment, metadata, freshness, and content checks. Older peers ignore
    /// this additive field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_frame_path: Option<String>,
    /// Optional window metadata and capture timestamp paired with the frame at
    /// `window_frame_path` (see
    /// [`crate::window_frame_info::WindowFrameInfo`]). Kept as raw JSON so a
    /// malformed value never fails the request: it is validated only when a
    /// window frame is considered, and ignored otherwise. Older peers ignore
    /// this additive field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_frame_info: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DaemonResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

impl DaemonRequest {
    /// A bare request; set further fields with struct update syntax.
    pub fn new(method: impl Into<String>) -> Self {
        Self {
            method: method.into(),
            name: None,
            args: None,
            session_id: None,
            observation_origin: None,
            client_kind: None,
            display_frame_path: None,
            display_frame_info: None,
            window_frame_path: None,
            window_frame_info: None,
        }
    }

    /// Asks a daemon who it is: the smallest exchange that proves one serves
    /// the socket.
    pub fn metadata() -> Self {
        Self::new("metadata")
    }

    /// An operator command answered by the daemon itself, without a session.
    pub fn direct(method: impl Into<String>, args: Option<serde_json::Value>) -> Self {
        Self {
            args,
            observation_origin: Some(ToolObservationOrigin::Direct),
            ..Self::new(method)
        }
    }

    /// Asks a daemon for its read-only, content-free authorization state
    /// (including permission mode and active launch grants).
    pub fn authorization_status() -> Self {
        Self::direct("authorization_status", None)
    }
}

impl DaemonResponse {
    /// The answer to [`DaemonRequest::metadata`].
    pub fn into_metadata(self) -> anyhow::Result<DaemonMetadata> {
        if !self.ok {
            anyhow::bail!(
                "daemon metadata request failed: {}",
                self.error.unwrap_or_else(|| "unknown error".into())
            );
        }
        serde_json::from_value(
            self.result
                .ok_or_else(|| anyhow::anyhow!("daemon metadata response omitted result"))?,
        )
        .map_err(Into::into)
    }

    pub fn ok(result: serde_json::Value) -> Self {
        Self {
            ok: true,
            result: Some(result),
            error: None,
            exit_code: None,
        }
    }

    pub fn err(message: impl Into<String>, exit_code: i32) -> Self {
        Self {
            ok: false,
            result: None,
            error: Some(message.into()),
            exit_code: Some(exit_code),
        }
    }
}

/// Perform the daemon identity/version handshake used by embedded startup and
/// imported SDK diagnostics. Unlike a connect-only probe, this proves the
/// endpoint speaks the expected Cua wire protocol.
pub fn request_daemon_metadata(socket_path: &str) -> anyhow::Result<DaemonMetadata> {
    send_request(socket_path, &DaemonRequest::metadata())?.into_metadata()
}

/// Probe whether a daemon is listening on `socket_path`.
///
/// On Windows this uses `WaitNamedPipeW` without consuming a pipe instance.
/// Unix probes with the protocol's read-only `list` request.
pub fn is_daemon_listening(socket_path: &str) -> bool {
    #[cfg(target_os = "windows")]
    {
        crate::ipc::wait_named_pipe(socket_path).is_ok()
    }
    #[cfg(not(target_os = "windows"))]
    {
        let request = DaemonRequest::new("list");
        send_request(socket_path, &request)
            .ok()
            .is_some_and(|response| response.ok)
    }
}

/// Whether any instance of the named pipe `socket_path` exists, free or busy.
/// A named pipe vanishes with its last server instance, so this stays true
/// while a daemon still holds its pipe, even when every instance is taken.
#[cfg(target_os = "windows")]
pub fn named_pipe_exists(socket_path: &str) -> bool {
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    match crate::ipc::wait_named_pipe(socket_path) {
        Ok(()) => true,
        Err(error) => error.raw_os_error() != Some(ERROR_FILE_NOT_FOUND),
    }
}

/// Whether a serving daemon runs tool calls yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolGate {
    Open,
    /// Every tool call returns `permissions_pending` (macOS, before the
    /// Accessibility and Screen Recording grants arrive).
    PermissionsPending,
}

/// Who holds a daemon socket path, read by [`probe_presence`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonPresence {
    /// Nothing answers, nothing holds the lock, and no socket file is left.
    Absent,
    /// Nothing answers or holds the lock, but a dead daemon left its socket
    /// file. The next launch clears it. A path that is not a socket is never
    /// stale.
    Stale { socket_file: std::path::PathBuf },
    /// A process holds the daemon lock without answering: a launch that has
    /// not started serving yet, or a daemon finishing its shutdown.
    Starting { lock_held: std::path::PathBuf },
    /// A daemon answers on the socket.
    Serving { pid: u32, gate: ToolGate },
}

/// How long [`probe_presence`] waits for an answer. A daemon that has bound
/// its socket but not yet started accepting reads as `Starting`.
const PRESENCE_REPLY_DEADLINE: Duration = Duration::from_secs(2);

/// Read the daemon's presence on `socket_path` from its answer, its lock and
/// its socket file together. The lock is tried and released at once, never
/// held, so a launch waiting on it is delayed by an instant at most.
pub fn probe_presence(socket_path: &str) -> DaemonPresence {
    if let Some(metadata) = probe_metadata(socket_path) {
        return DaemonPresence::Serving {
            pid: metadata.pid,
            gate: if metadata.permissions_pending {
                ToolGate::PermissionsPending
            } else {
                ToolGate::Open
            },
        };
    }
    let lock_path = crate::paths::AppPaths::pipe_lock_for(socket_path);
    if lock_is_held(&lock_path) {
        return DaemonPresence::Starting {
            lock_held: lock_path,
        };
    }
    // A named pipe vanishes with its last server, so only Unix leaves a file.
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt as _;
        if std::fs::symlink_metadata(socket_path)
            .is_ok_and(|metadata| metadata.file_type().is_socket())
        {
            return DaemonPresence::Stale {
                socket_file: socket_path.into(),
            };
        }
    }
    DaemonPresence::Absent
}

fn probe_metadata(socket_path: &str) -> Option<DaemonMetadata> {
    let request = DaemonRequest::metadata();
    // Opening a pipe that has no instance retries for seconds, so check for
    // one first without consuming it.
    #[cfg(windows)]
    if !is_daemon_listening(socket_path) {
        return None;
    }
    #[cfg(any(unix, windows))]
    let response = exchange(socket_path, &request, PRESENCE_REPLY_DEADLINE).ok()?;
    #[cfg(not(any(unix, windows)))]
    let response = send_request(socket_path, &request).ok()?;
    response.into_metadata().ok()
}

/// Only a regular file counts as a lock. On Unix the file opens without
/// blocking, so a FIFO left at the lock path cannot hang the probe.
fn lock_is_held(lock_path: &std::path::Path) -> bool {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    let Ok(lock) = options.open(lock_path) else {
        return false;
    };
    if !lock.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return false;
    }
    matches!(lock.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

/// Room left for the daemon to accept the connection, parse the request, run
/// a tool for its full budget and serialize the reply.
const DAEMON_OVERHEAD_ALLOWANCE: Duration = Duration::from_secs(30);

/// Longest a client waits for the daemon's reply to one request. The largest
/// budget a caller can ask any tool for ([`crate::tool_schema::TIMEOUT_MS_MAX`])
/// fits under it with [`DAEMON_OVERHEAD_ALLOWANCE`] to spare, so a tool that
/// legitimately uses its whole budget still gets its result delivered.
pub const REPLY_DEADLINE: Duration = Duration::from_millis(crate::tool_schema::TIMEOUT_MS_MAX)
    .saturating_add(DAEMON_OVERHEAD_ALLOWANCE);

/// Send one newline-delimited request and read one response.
///
/// Reads and writes retry transient timeouts until [`REPLY_DEADLINE`] so slow
/// accessibility walks and large screenshots are supported.
#[cfg(any(unix, windows))]
pub fn send_request(socket_path: &str, request: &DaemonRequest) -> anyhow::Result<DaemonResponse> {
    exchange(socket_path, request, REPLY_DEADLINE)
}

/// Send one newline-delimited request bounded by `reply_deadline` across
/// connect, write, and read.
#[cfg(any(unix, windows))]
pub fn send_request_with_timeout(
    socket_path: &str,
    request: &DaemonRequest,
    reply_deadline: Duration,
) -> anyhow::Result<DaemonResponse> {
    exchange(socket_path, request, reply_deadline)
}

#[cfg(any(unix, windows))]
fn exchange(
    socket_path: &str,
    request: &DaemonRequest,
    reply_deadline: Duration,
) -> anyhow::Result<DaemonResponse> {
    use crate::ipc::{ConnectPolicy, ExchangeError, LocalIpcClient};

    // One deadline covers connecting, writing and reading, so a short
    // `reply_deadline` such as the presence probe's bounds the whole exchange.
    let reply_by = std::time::Instant::now() + reply_deadline;
    let mut client =
        LocalIpcClient::connect(socket_path, ConnectPolicy::REQUEST.within(reply_deadline))
            .map_err(|error| anyhow::anyhow!("connect to {socket_path}: {error}"))?;
    let response_line = client
        .exchange_line(serde_json::to_string(request)?.as_bytes(), reply_by)
        .map_err(|error| match error {
            ExchangeError::Write(error) | ExchangeError::Read(error) => anyhow::Error::from(error),
            ExchangeError::TimedOut { received } => anyhow::anyhow!(
                "timed out after {reply_deadline:?} waiting for daemon response (received {received} bytes so far); \
                 the daemon may still be running the request"
            ),
            ExchangeError::Closed => anyhow::anyhow!("daemon closed connection without response"),
        })?;
    Ok(serde_json::from_str(&response_line)?)
}

#[cfg(not(any(unix, windows)))]
pub fn send_request(socket_path: &str, _request: &DaemonRequest) -> anyhow::Result<DaemonResponse> {
    anyhow::bail!("daemon client not supported on this platform (socket path: {socket_path})");
}

#[cfg(not(any(unix, windows)))]
pub fn send_request_with_timeout(
    socket_path: &str,
    _request: &DaemonRequest,
    _reply_deadline: Duration,
) -> anyhow::Result<DaemonResponse> {
    anyhow::bail!("daemon client not supported on this platform (socket path: {socket_path})");
}

/// Query a running daemon's read-only authorization status with a short
/// deadline so startup and `doctor` probes never hang behind a wedged daemon.
pub fn request_authorization_status(socket_path: &str) -> anyhow::Result<serde_json::Value> {
    let response = send_request_with_timeout(
        socket_path,
        &DaemonRequest::authorization_status(),
        PRESENCE_REPLY_DEADLINE,
    )?;
    if !response.ok {
        anyhow::bail!(
            "daemon authorization_status request failed: {}",
            response.error.unwrap_or_else(|| "unknown error".into())
        );
    }
    response
        .result
        .ok_or_else(|| anyhow::anyhow!("daemon authorization_status response omitted result"))
}

#[cfg(test)]
mod tests {
    use super::{
        current_daemon_metadata, DaemonClientKind, DaemonRequest, ToolObservationOrigin,
        DAEMON_OVERHEAD_ALLOWANCE, REPLY_DEADLINE,
    };
    use std::time::Duration;

    #[test]
    fn the_reply_deadline_outlasts_every_tool_budget() {
        let budget_ms = crate::tool_schema::TIMEOUT_MS_MAX;
        assert!(
            REPLY_DEADLINE >= Duration::from_millis(budget_ms) + DAEMON_OVERHEAD_ALLOWANCE,
            "a tool may use {budget_ms} ms and the client gives up after {REPLY_DEADLINE:?}"
        );
    }

    #[test]
    fn legacy_request_without_additive_fields_deserializes() {
        let request: DaemonRequest = serde_json::from_value(serde_json::json!({
            "method": "call",
            "name": "list_apps",
            "args": {}
        }))
        .unwrap();
        assert_eq!(request.session_id, None);
        assert_eq!(request.observation_origin, None);
        assert_eq!(request.client_kind, None);
    }

    #[test]
    fn direct_client_kind_is_bounded_and_snake_case() {
        let request = DaemonRequest {
            method: "call".into(),
            name: Some("start_session".into()),
            args: None,
            session_id: None,
            observation_origin: Some(ToolObservationOrigin::Direct),
            client_kind: Some(DaemonClientKind::TypescriptSdk),
            display_frame_path: None,
            display_frame_info: None,
            window_frame_path: None,
            window_frame_info: None,
        };
        let value = serde_json::to_value(request).unwrap();
        assert_eq!(value["client_kind"], "typescript_sdk");
        assert!(value.get("application_name").is_none());
        assert!(value.get("package_name").is_none());
    }

    #[test]
    fn observation_origin_is_snake_case() {
        assert_eq!(
            serde_json::to_value(ToolObservationOrigin::McpProxy).unwrap(),
            "mcp_proxy"
        );
    }

    #[test]
    fn metadata_from_a_daemon_without_a_gate_reads_as_open() {
        let mut older = serde_json::to_value(current_daemon_metadata()).unwrap();
        older.as_object_mut().unwrap().remove("permissions_pending");
        let metadata: super::DaemonMetadata = serde_json::from_value(older).unwrap();
        assert!(!metadata.permissions_pending);
        assert_eq!(metadata.capture_ready, None);
        assert_eq!(metadata.capture_ready_reason, None);
        assert_eq!(metadata.capture_warmup_ms, None);
        assert_eq!(metadata.display_frame_handoff, None);
        assert_eq!(metadata.display_frame_info_version, None);
        assert_eq!(metadata.window_frame_handoff, None);
        assert_eq!(metadata.window_frame_info_version, None);
    }

    #[test]
    fn window_frame_fields_are_additive_and_never_fail_decoding() {
        let bare = serde_json::to_value(DaemonRequest::new("call")).unwrap();
        assert!(bare.get("window_frame_path").is_none());
        assert!(bare.get("window_frame_info").is_none());

        let legacy: DaemonRequest = serde_json::from_value(
            serde_json::json!({"method": "call", "name": "get_window_state"}),
        )
        .unwrap();
        assert_eq!(legacy.window_frame_path, None);
        assert_eq!(legacy.window_frame_info, None);

        let with_frame = DaemonRequest {
            window_frame_path: Some("/var/tmp/sock/stage/window.png".into()),
            ..DaemonRequest::new("call")
        };
        let encoded = serde_json::to_value(&with_frame).unwrap();
        assert_eq!(
            encoded["window_frame_path"],
            "/var/tmp/sock/stage/window.png"
        );
        let decoded: DaemonRequest = serde_json::from_value(encoded).unwrap();
        assert_eq!(
            decoded.window_frame_path.as_deref(),
            Some("/var/tmp/sock/stage/window.png")
        );

        for info in [
            serde_json::json!({"version": 1, "window": {}}),
            serde_json::json!("not an object"),
            serde_json::json!({"version": 99}),
        ] {
            let decoded: DaemonRequest = serde_json::from_value(serde_json::json!({
                "method": "call",
                "name": "get_window_state",
                "window_frame_path": "/var/tmp/sock/stage/window.png",
                "window_frame_info": info,
            }))
            .unwrap();
            assert_eq!(decoded.window_frame_info, Some(info));
        }

        let bare_meta = serde_json::to_value(current_daemon_metadata()).unwrap();
        assert!(bare_meta.get("window_frame_handoff").is_none());
        assert!(bare_meta.get("window_frame_info_version").is_none());
    }

    #[test]
    fn display_frame_path_is_additive_and_omitted_when_none() {
        let bare = serde_json::to_value(DaemonRequest::new("call")).unwrap();
        assert!(bare.get("display_frame_path").is_none());
        let with_frame = DaemonRequest {
            display_frame_path: Some("/var/tmp/sock/stage/frame.png".into()),
            ..DaemonRequest::new("call")
        };
        let encoded = serde_json::to_value(&with_frame).unwrap();
        assert_eq!(
            encoded["display_frame_path"],
            "/var/tmp/sock/stage/frame.png"
        );
        let decoded: DaemonRequest = serde_json::from_value(encoded).unwrap();
        assert_eq!(
            decoded.display_frame_path.as_deref(),
            Some("/var/tmp/sock/stage/frame.png")
        );
    }

    #[test]
    fn display_frame_info_is_additive_and_never_fails_decoding() {
        let bare = serde_json::to_value(DaemonRequest::new("call")).unwrap();
        assert!(bare.get("display_frame_info").is_none());
        // Any JSON shape decodes; validation happens only where it is used.
        for info in [
            serde_json::json!({"version": 1, "display": {}}),
            serde_json::json!("not an object"),
            serde_json::json!({"version": 99}),
        ] {
            let decoded: DaemonRequest = serde_json::from_value(serde_json::json!({
                "method": "call",
                "name": "get_window_state",
                "display_frame_path": "/var/tmp/sock/stage/frame.png",
                "display_frame_info": info,
            }))
            .unwrap();
            assert_eq!(decoded.display_frame_info, Some(info));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_stalled_socket_daemon_times_out_at_the_reply_deadline() {
        use std::io::{BufRead as _, BufReader, Write as _};

        let directory = tempfile::Builder::new()
            .prefix("cua-daemon-")
            .tempdir_in("/tmp")
            .unwrap();
        let path = directory.path().join("stalled.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let served = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut request = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut request)
                .unwrap();
            assert!(request.starts_with("{\"method\":\"metadata\""), "{request}");
            (&stream).write_all(b"{\"ok\":").unwrap();
            let _ = released.recv();
        });

        let request = DaemonRequest::new("metadata");
        let error = super::exchange(path.to_str().unwrap(), &request, Duration::from_millis(300))
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "timed out after 300ms waiting for daemon response (received 6 bytes so far); \
             the daemon may still be running the request"
        );
        release.send(()).unwrap();
        served.join().unwrap();
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stalled_pipe_daemon_times_out_at_the_reply_deadline() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
        use tokio::net::windows::named_pipe::ServerOptions;

        let name = format!(r"\\.\pipe\cua-driver-stalled-reply-{}", std::process::id());
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&name)
            .unwrap();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let served = tokio::spawn(async move {
            server.connect().await.unwrap();
            let mut server = BufReader::new(server);
            let mut request = String::new();
            server.read_line(&mut request).await.unwrap();
            assert!(request.starts_with("{\"method\":\"metadata\""), "{request}");
            server.get_mut().write_all(b"{\"ok\":").await.unwrap();
            release_rx.await.unwrap();
        });

        let reply_deadline = Duration::from_millis(300);
        let error = tokio::task::spawn_blocking(move || {
            let request = DaemonRequest::new("metadata");
            super::exchange(&name, &request, reply_deadline).unwrap_err()
        })
        .await
        .unwrap();
        assert_eq!(
            error.to_string(),
            "timed out after 300ms waiting for daemon response (received 6 bytes so far); \
             the daemon may still be running the request"
        );
        release_tx.send(()).unwrap();
        served.await.unwrap();
    }
}

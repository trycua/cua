// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Local daemon server and client for `cua-driver serve`/`stop`/`status`.
//!
//! Protocol: line-delimited JSON over a Unix domain socket or Windows named
//! pipe.
//!
//! Request shapes:
//!   {"method":"call","name":"<tool>","args":{...}}
//!   {"method":"list"}
//!   {"method":"describe","name":"<tool>"}
//!   {"method":"shutdown"}
//!
//! Response shapes:
//!   {"ok":true,"result":...}
//!   {"ok":false,"error":"...","exit_code":1}
//!
//! The socket file is at:
//!   macOS  — ~/Library/Caches/cua-driver/cua-driver.sock
//!   Linux  — ~/.cache/cua-driver/cua-driver.sock
//!   Windows — \\.\pipe\cua-driver
//!
//! Source-installed local builds use the corresponding `cua-driver-local`
//! namespace on every platform.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

#[cfg(target_os = "windows")]
use cua_driver_core::daemon::named_pipe_exists;
pub use cua_driver_core::daemon::{
    is_daemon_listening, send_request, DaemonRequest, DaemonResponse, ToolObservationOrigin,
};
use cua_driver_core::daemon::{probe_presence, DaemonPresence, ToolGate};
use cua_driver_core::paths::AppPaths;

static ACTIVE_PROXY_SESSIONS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

#[derive(Clone, Debug)]
struct TrustedResumeRecord {
    options: cua_driver_sdk::TrustedSessionOptions,
    transport_session: String,
    expires_at: std::time::Instant,
}

struct TrustedConnectionSession {
    session: std::sync::Arc<cua_driver_sdk::CuaDriverSession>,
    options: cua_driver_sdk::TrustedSessionOptions,
    transport_session: String,
    resume_credential: String,
}

type TrustedResumeRegistry =
    std::sync::Arc<tokio::sync::Mutex<HashMap<String, TrustedResumeRecord>>>;

fn new_resume_credential() -> String {
    format!("resume-{}", uuid::Uuid::new_v4())
}

fn resume_expiry(options: &cua_driver_sdk::TrustedSessionOptions) -> std::time::Instant {
    std::time::Instant::now() + std::time::Duration::from_secs(options.idle_ttl_seconds.max(1))
}

fn bind_trusted_connection(
    sdk: &crate::sdk_adapter::SdkAdapter,
    options: cua_driver_sdk::TrustedSessionOptions,
    transport_session: String,
) -> Result<TrustedConnectionSession, String> {
    let session = sdk.create_trusted_session_for_transport(options.clone(), &transport_session)?;
    Ok(TrustedConnectionSession {
        session,
        options,
        transport_session,
        resume_credential: new_resume_credential(),
    })
}

async fn resume_trusted_connection(
    sdk: &crate::sdk_adapter::SdkAdapter,
    registry: &TrustedResumeRegistry,
    credential: &str,
) -> Result<TrustedConnectionSession, String> {
    let record = take_trusted_resume_record(registry, credential).await?;
    bind_trusted_connection(sdk, record.options, record.transport_session)
}

#[cfg(any(unix, target_os = "windows"))]
fn reap_finished_connections(connection_tasks: &mut tokio::task::JoinSet<()>) {
    while let Some(result) = connection_tasks.try_join_next() {
        if let Err(error) = result {
            if error.is_panic() {
                tracing::warn!("service connection task panicked: {error}");
            }
        }
    }
}

async fn take_trusted_resume_record(
    registry: &TrustedResumeRegistry,
    credential: &str,
) -> Result<TrustedResumeRecord, String> {
    // Remove before validation so every presented credential is single use,
    // including expired or otherwise invalid attempts.
    let now = std::time::Instant::now();
    let record = {
        let mut records = registry.lock().await;
        let record = records.remove(credential);
        records.retain(|_, candidate| candidate.expires_at > now);
        record
    }
    .ok_or_else(|| "trusted session resume credential is unavailable or already used".to_owned())?;
    if now >= record.expires_at {
        return Err("trusted session resume credential expired".to_owned());
    }
    Ok(record)
}

async fn detach_trusted_connection(
    registry: &TrustedResumeRegistry,
    connection: TrustedConnectionSession,
) {
    connection.session.close();
    let now = std::time::Instant::now();
    let mut records = registry.lock().await;
    records.retain(|_, candidate| candidate.expires_at > now);
    records.insert(
        connection.resume_credential,
        TrustedResumeRecord {
            expires_at: resume_expiry(&connection.options),
            options: connection.options,
            transport_session: connection.transport_session,
        },
    );
}

async fn end_trusted_connection(connection: &TrustedConnectionSession) -> Result<(), String> {
    let result = connection
        .session
        .call_tool(
            "end_session".to_owned(),
            serde_json::json!({"session": connection.options.public_session}).to_string(),
        )
        .await
        .map_err(|error| error.to_string())?;
    if result.is_error {
        return Err(if result.text.is_empty() {
            "trusted session cleanup did not complete".to_owned()
        } else {
            result.text
        });
    }
    Ok(())
}

fn active_proxy_sessions() -> &'static Mutex<HashSet<String>> {
    ACTIVE_PROXY_SESSIONS.get_or_init(|| Mutex::new(HashSet::new()))
}

#[cfg(any(unix, target_os = "windows"))]
fn release_active_proxy_sessions() {
    if let Some(sessions) = ACTIVE_PROXY_SESSIONS.get() {
        let mut sessions = sessions.lock().unwrap();
        sessions.clear();
        sessions.shrink_to_fit();
    }
}

fn is_active_proxy_session(session: Option<&str>) -> bool {
    session.is_some_and(|session| active_proxy_sessions().lock().unwrap().contains(session))
}

fn inject_browser_approvals(tool_name: &str, args: &mut serde_json::Value, session: Option<&str>) {
    if tool_name == "browser_download" && is_active_proxy_session(session) {
        if let Some(arguments) = args.as_object_mut() {
            arguments.insert(
                cua_driver_core::browser::download::MCP_HOST_DOWNLOAD_APPROVAL_ARG.to_owned(),
                serde_json::Value::Bool(true),
            );
        }
    }
}

/// Whether `tool_name` manages session lifecycle and so must be EXEMPT from the
/// resurrection guard. `start_session` revives an ended id (the explicit,
/// caller-intended way to reuse one) and `end_session` is idempotent — both
/// would be wrongly rejected if the guard gated them on an already-ended id.
fn is_session_lifecycle_tool(tool_name: &str) -> bool {
    matches!(tool_name, "start_session" | "end_session")
}

fn history_control_response(
    registry: &crate::sdk_adapter::SdkAdapter,
    request: &DaemonRequest,
    trusted_cli_request: bool,
) -> DaemonResponse {
    if !trusted_cli_request
        || request.client_kind != Some(cua_driver_core::daemon::DaemonClientKind::Cli)
        || request.observation_origin != Some(ToolObservationOrigin::Direct)
    {
        return DaemonResponse::err("history_control_requires_local_cli", 77);
    }
    let operation = request
        .args
        .as_ref()
        .and_then(|value| value.get("operation"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("status");
    let Some(history) = registry.history() else {
        return if operation == "status" {
            DaemonResponse::ok(serde_json::json!({
                "supported": cfg!(any(
                    target_os = "macos",
                    target_os = "windows",
                    target_os = "linux"
                )),
                "admitted": false,
                "enabled": false,
                "paused": false,
                "encrypted": true,
                "health": "not_admitted"
            }))
        } else {
            DaemonResponse::err("history_preview_not_admitted", 77)
        };
    };
    let result: Result<serde_json::Value, cua_driver_core::history::HistoryError> = match operation
    {
        "status" => serde_json::to_value(history.status()).map_err(|_| {
            cua_driver_core::history::HistoryError::new(
                cua_driver_core::history::HistoryHealthCategory::StorageCorrupt,
            )
        }),
        "enable" => history.enable().and_then(|status| {
            serde_json::to_value(status).map_err(|_| {
                cua_driver_core::history::HistoryError::new(
                    cua_driver_core::history::HistoryHealthCategory::StorageCorrupt,
                )
            })
        }),
        "disable" => history.disable().and_then(|status| {
            serde_json::to_value(status).map_err(|_| {
                cua_driver_core::history::HistoryError::new(
                    cua_driver_core::history::HistoryHealthCategory::StorageCorrupt,
                )
            })
        }),
        "pause" => history.pause().and_then(|status| {
            serde_json::to_value(status).map_err(|_| {
                cua_driver_core::history::HistoryError::new(
                    cua_driver_core::history::HistoryHealthCategory::StorageCorrupt,
                )
            })
        }),
        "resume" => history.resume().and_then(|status| {
            serde_json::to_value(status).map_err(|_| {
                cua_driver_core::history::HistoryError::new(
                    cua_driver_core::history::HistoryHealthCategory::StorageCorrupt,
                )
            })
        }),
        "flush" => history.flush().and_then(|status| {
            serde_json::to_value(status).map_err(|_| {
                cua_driver_core::history::HistoryError::new(
                    cua_driver_core::history::HistoryHealthCategory::StorageCorrupt,
                )
            })
        }),
        "delete" => history.delete_all().and_then(|status| {
            serde_json::to_value(status).map_err(|_| {
                cua_driver_core::history::HistoryError::new(
                    cua_driver_core::history::HistoryHealthCategory::StorageCorrupt,
                )
            })
        }),
        "list" | "show" => {
            let args = request.args.as_ref().unwrap_or(&serde_json::Value::Null);
            let sequence = (operation == "show")
                .then(|| args.get("sequence").and_then(serde_json::Value::as_u64))
                .flatten();
            let limit = if operation == "show" {
                Some(1)
            } else {
                args.get("limit")
                    .and_then(serde_json::Value::as_u64)
                    .map(|value| value as usize)
            };
            history
                .query(
                    cua_driver_core::history::HistoryQuery {
                        limit,
                        session_id: None,
                        since_sequence: sequence,
                        until_sequence: sequence,
                    },
                    cua_driver_core::history::HistoryAccessOperation::LocalCli,
                )
                .map(|events| serde_json::json!({"events": events, "metadata_only": true}))
        }
        _ => return DaemonResponse::err("unknown_history_operation", 64),
    };
    match result {
        Ok(value) => DaemonResponse::ok(value),
        Err(error) => DaemonResponse::err(error.code(), 1),
    }
}

async fn history_control_response_async(
    registry: std::sync::Arc<crate::sdk_adapter::SdkAdapter>,
    request: DaemonRequest,
    trusted_cli_request: bool,
) -> DaemonResponse {
    // Native credential stores are synchronous at this boundary. Linux's
    // Secret Service adapter may drive its own async runtime internally, which
    // must not be entered from a Tokio request worker. Keep key creation,
    // deletion, and encrypted-store I/O off the daemon's async executor on all
    // platforms so one control request cannot stall unrelated clients.
    tokio::task::spawn_blocking(move || {
        history_control_response(&registry, &request, trusted_cli_request)
    })
    .await
    .unwrap_or_else(|error| {
        DaemonResponse::err(format!("history_control_worker_failed: {error}"), 1)
    })
}

fn history_relaunch_state_response(
    request: &DaemonRequest,
    trusted_cli_request: bool,
) -> DaemonResponse {
    if !trusted_cli_request
        || request.client_kind != Some(cua_driver_core::daemon::DaemonClientKind::Cli)
        || request.observation_origin != Some(ToolObservationOrigin::Direct)
    {
        return DaemonResponse::err("history_relaunch_state_requires_local_cli", 77);
    }
    DaemonResponse::ok(
        serde_json::to_value(crate::history_runtime::daemon_launch_state())
            .expect("daemon launch state is serializable"),
    )
}

// ── Paths ─────────────────────────────────────────────────────────────────────

/// Returns the platform default socket/pipe path.
pub fn default_socket_path() -> String {
    crate::bundle::app_paths().socket
}

/// Where `serve` records its PID.
pub enum PidFile {
    /// The file `--pid-file` names, on any socket.
    At(String),
    /// The default pid file, only while serving the default endpoint. That
    /// file identifies the default daemon, so a daemon on another socket must
    /// not overwrite it.
    DefaultEndpoint,
}

impl PidFile {
    pub fn from_arg(pid_file: Option<String>) -> Self {
        pid_file.map_or(Self::DefaultEndpoint, Self::At)
    }

    fn path(&self, serves_default_endpoint: impl FnOnce() -> bool) -> Option<String> {
        match self {
            Self::At(path) => Some(path.clone()),
            Self::DefaultEndpoint => serves_default_endpoint().then(default_pid_file_path),
        }
    }
}

/// Returns the platform default PID file path.
fn default_pid_file_path() -> String {
    crate::bundle::app_paths().pid_file
}

// ── Protocol types ────────────────────────────────────────────────────────────

fn daemon_observation_transport(req: &DaemonRequest) -> Option<crate::telemetry::Transport> {
    match req.observation_origin {
        Some(ToolObservationOrigin::McpProxy) => Some(crate::telemetry::Transport::McpStdio),
        Some(ToolObservationOrigin::Direct) => Some(crate::telemetry::Transport::Daemon),
        // Legacy callers did not declare ownership. Leaving them unobserved
        // preserves the legacy proxy as the single emitter during rollout;
        // current direct callers explicitly select `Direct` above.
        None => None,
    }
}

fn observe_daemon_result(
    observation: Option<(
        cua_driver_core::server::ToolObservationTimer,
        crate::telemetry::Transport,
    )>,
    session_context: Option<cua_driver_core::session::SessionToolContext>,
    result: serde_json::Value,
) -> serde_json::Value {
    let Some((timer, transport)) = observation else {
        return result;
    };
    let response = cua_driver_core::protocol::Response::ok(serde_json::Value::Null, result);
    let outcome = timer.finish(&response);
    if let Some(context) = session_context {
        context.complete(&outcome);
    }
    crate::telemetry::capture_tool_completed(outcome, transport);
    match response.body {
        cua_driver_core::protocol::ResponseBody::Result { result } => result,
        cua_driver_core::protocol::ResponseBody::Error { .. } => {
            unreachable!("constructed ok response")
        }
    }
}

fn observe_daemon_error(
    observation: Option<(
        cua_driver_core::server::ToolObservationTimer,
        crate::telemetry::Transport,
    )>,
    exit_code: i32,
) {
    let Some((timer, transport)) = observation else {
        return;
    };
    let response = cua_driver_core::protocol::Response::ok(
        serde_json::Value::Null,
        serde_json::json!({
            "content": [],
            "isError": true,
            "structuredContent": { "exit_code": exit_code },
        }),
    );
    crate::telemetry::capture_tool_completed(timer.finish(&response), transport);
}

async fn invoke_daemon_tool(
    sdk: &std::sync::Arc<crate::sdk_adapter::SdkAdapter>,
    req: DaemonRequest,
) -> DaemonResponse {
    if let Some(refusal) = sdk.permissions_pending_result() {
        return permissions_pending_response(req.observation_origin, refusal);
    }
    let observation_transport = daemon_observation_transport(&req);
    let direct_client_kind = req.client_kind;
    let raw_name = req.name.as_deref().unwrap_or("").to_owned();
    let tool_name = if raw_name == "type_text_chars" {
        eprintln!(
            "[cua-driver-rs] deprecated tool name 'type_text_chars' — use 'type_text' instead."
        );
        "type_text".to_owned()
    } else {
        raw_name
    };
    let known_tool = sdk.is_known_tool(&tool_name);
    let mut args = req
        .args
        .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()));
    cua_driver_core::tool_args::sanitize_reserved_args(&mut args);
    let effective_session =
        cua_driver_core::tool_args::apply_session_identity(&mut args, req.session_id.as_deref());
    let operation = cua_driver_core::server::tool_operation(&tool_name, Some(&args));
    let observation = observation_transport.map(|transport| {
        (
            cua_driver_core::server::ToolObservationTimer::start_with_operation(
                tool_name.clone(),
                operation,
                known_tool,
                true,
                cua_driver_core::server::StdioExecutionPath::DirectDaemon,
            ),
            transport,
        )
    });

    if let Some(sid) = &effective_session {
        if !is_session_lifecycle_tool(&tool_name)
            && sdk.is_session_ended(sid, req.session_id.as_deref())
        {
            // An unnamed call's lifecycle id is the transport session, which
            // is not a label the caller can pass back to start_session.
            let public_label = (req.session_id.as_deref() != Some(sid.as_str())).then_some(sid);
            // The same tool result the in-process runtime returns, so every
            // socket client can branch on the `session_ended` code.
            let refusal = serde_json::to_value(cua_driver_core::tool::session_ended_refusal(
                public_label.map(String::as_str),
            ))
            .expect("tool result is serializable");
            return DaemonResponse::ok(observe_daemon_result(observation, None, refusal));
        }
    }

    if !known_tool {
        observe_daemon_error(observation, 64);
        return DaemonResponse::err(format!("Unknown tool: {tool_name}"), 64);
    }

    if let Err(error) = cua_driver_core::authorization::authorize_tool_call(&tool_name, &args) {
        observe_daemon_error(observation, 1);
        return DaemonResponse::err(error.to_string(), 1);
    }

    inject_browser_approvals(&tool_name, &mut args, req.session_id.as_deref());

    let session_context = observation_transport.and_then(|transport| {
        let transport = match transport {
            crate::telemetry::Transport::McpStdio => {
                cua_driver_core::session::SessionTransport::McpStdio
            }
            crate::telemetry::Transport::McpHttp => {
                cua_driver_core::session::SessionTransport::McpHttp
            }
            crate::telemetry::Transport::Cli => cua_driver_core::session::SessionTransport::Cli,
            crate::telemetry::Transport::Daemon => {
                cua_driver_core::session::SessionTransport::Daemon
            }
        };
        let client_kind = match transport {
            cua_driver_core::session::SessionTransport::McpStdio
            | cua_driver_core::session::SessionTransport::McpHttp => {
                cua_driver_core::session::SessionClientKind::Mcp
            }
            cua_driver_core::session::SessionTransport::Cli => {
                cua_driver_core::session::SessionClientKind::Cli
            }
            cua_driver_core::session::SessionTransport::Daemon => match direct_client_kind {
                Some(cua_driver_core::daemon::DaemonClientKind::Cli) => {
                    cua_driver_core::session::SessionClientKind::Cli
                }
                Some(cua_driver_core::daemon::DaemonClientKind::PythonSdk) => {
                    cua_driver_core::session::SessionClientKind::PythonSdk
                }
                Some(cua_driver_core::daemon::DaemonClientKind::TypescriptSdk) => {
                    cua_driver_core::session::SessionClientKind::TypescriptSdk
                }
                Some(cua_driver_core::daemon::DaemonClientKind::Unknown) | None => {
                    cua_driver_core::session::SessionClientKind::Direct
                }
            },
        };
        sdk.begin_tool_call(&tool_name, &args, transport, client_kind)
    });

    let result_value = match sdk.invoke_raw(&tool_name, args).await {
        Ok(result) => result,
        Err(error) => {
            observe_daemon_error(observation, 1);
            return DaemonResponse::err(error, 1);
        }
    };
    DaemonResponse::ok(observe_daemon_result(
        observation,
        session_context,
        result_value,
    ))
}

/// Read the PID stored in `pid_file_path`, if any.
pub fn read_pid_file(pid_file_path: &str) -> Option<u32> {
    std::fs::read_to_string(pid_file_path)
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

/// Remove `pid_file_path` only while it still names this process. The default
/// pid file is shared by daemons on different sockets, so another daemon may
/// own it by the time this one exits.
fn remove_owned_pid_file(pid_file_path: &str) {
    if read_pid_file(pid_file_path) == Some(std::process::id()) {
        let _ = std::fs::remove_file(pid_file_path);
    }
}

/// The one refusal for a launch that finds another daemon on its socket,
/// whether that daemon answers or still holds the lock while it starts.
fn already_running_message(socket_path: &str, pid: Option<u32>) -> String {
    let pid_hint = pid.map(|pid| format!(" (pid {pid})")).unwrap_or_default();
    format!(
        "Cua Driver daemon is already running on {socket_path}{pid_hint}. Run `cua-driver stop` first."
    )
}

/// How long a launch waits for the daemon lock. `stop` returns once the old
/// daemon stops answering, a moment before it drops the lock, and a presence
/// probe takes the lock for an instant.
const DAEMON_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Take an exclusive lock on `lock_path`, retrying for up to `wait` while
/// another daemon holds it. The OS drops the lock when the returned file
/// closes or the process dies, so a crashed daemon never blocks a relaunch.
fn claim_daemon_lock(
    lock_path: &std::path::Path,
    socket_path: &str,
    wait: std::time::Duration,
) -> anyhow::Result<std::fs::File> {
    if let Some(dir) = lock_path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let lock = options
        .open(lock_path)
        .map_err(|e| anyhow::anyhow!("open daemon lock {}: {e}", lock_path.display()))?;
    let deadline = std::time::Instant::now() + wait;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                anyhow::bail!("{}", already_running_message(socket_path, None))
            }
            Err(std::fs::TryLockError::Error(e)) => {
                anyhow::bail!("lock daemon {}: {e}", lock_path.display())
            }
        }
    }
}

// ── Server ────────────────────────────────────────────────────────────────────

#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct SocketIdentity {
    device: u64,
    inode: u64,
}

#[cfg(unix)]
fn socket_identity(socket_path: &str) -> anyhow::Result<SocketIdentity> {
    use std::os::unix::fs::MetadataExt as _;
    let metadata = std::fs::symlink_metadata(socket_path)?;
    Ok(SocketIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

#[cfg(unix)]
fn remove_owned_socket(socket_path: &str, identity: SocketIdentity) {
    let Ok(current) = socket_identity(socket_path) else {
        return;
    };
    if current == identity {
        let _ = std::fs::remove_file(socket_path);
    }
}

#[cfg(unix)]
fn secure_local_socket(socket_path: &str) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let permissions = std::fs::Permissions::from_mode(0o600);
    std::fs::set_permissions(socket_path, permissions)
        .map_err(|e| anyhow::anyhow!("secure local daemon socket {socket_path}: {e}"))
}

/// Take the standalone daemon's exclusive lock on `<socket>.lock`. Without
/// the lock, two launches that both pass the liveness probe unlink each
/// other's socket and orphan a daemon. The kernel drops the lock when the
/// returned file closes or the process dies.
#[cfg(unix)]
fn claim_standalone_socket(
    socket_path: &str,
    wait: std::time::Duration,
) -> anyhow::Result<std::fs::File> {
    claim_daemon_lock(&AppPaths::pipe_lock_for(socket_path), socket_path, wait)
}

/// Remove the socket a dead daemon left at `socket_path`. Only the lock holder
/// calls this, so no standalone daemon owns it. Anything that is not a socket
/// stays, and so does a socket something still listens on.
#[cfg(unix)]
fn remove_stale_socket(socket_path: &str) {
    use std::os::unix::fs::FileTypeExt as _;
    if std::fs::symlink_metadata(socket_path).is_ok_and(|metadata| metadata.file_type().is_socket())
        && !socket_accepts(socket_path)
    {
        let _ = std::fs::remove_file(socket_path);
    }
}

#[cfg(unix)]
fn prepare_embedded_socket_path(
    socket_path: &str,
    embedded: bool,
) -> anyhow::Result<Option<std::fs::File>> {
    if !embedded {
        return claim_standalone_socket(socket_path, DAEMON_LOCK_WAIT).map(Some);
    }
    match std::fs::symlink_metadata(socket_path) {
        Ok(_) => anyhow::bail!(
            "embedded daemon endpoint already exists at {socket_path}; the owning host must prove and remove its stale socket before spawn"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Reserve `socket_path` for this process until the returned lock drops. A
/// standalone daemon takes its lock; an embedded host already owns the name.
fn claim_socket(socket_path: &str) -> anyhow::Result<Option<std::fs::File>> {
    let embedded = cua_driver_core::embedded_mode();
    // Embedded endpoints are host-owned. The daemon must never unlink an
    // arbitrary pre-existing path between the host's safety check and bind.
    #[cfg(unix)]
    {
        prepare_embedded_socket_path(socket_path, embedded)
    }
    #[cfg(target_os = "windows")]
    {
        // Standalone pipes accept extra instances under one name, so a second
        // launch that passes the liveness probe would serve beside this one
        // and overwrite its pid file. Embedded daemons reserve their
        // host-chosen name with the first pipe instance instead.
        if embedded {
            return Ok(None);
        }
        claim_daemon_lock(
            &AppPaths::pipe_lock_for(socket_path),
            socket_path,
            DAEMON_LOCK_WAIT,
        )
        .map(Some)
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        let _ = (socket_path, embedded);
        Ok(None)
    }
}

/// Run the daemon server on `socket_path` after claiming it.
#[cfg(all(test, unix))]
async fn run_serve(
    sdk: std::sync::Arc<crate::sdk_adapter::SdkAdapter>,
    socket_path: &str,
    pid_file: Option<&PidFile>,
) -> anyhow::Result<()> {
    let socket_lock = claim_socket(socket_path)?;
    serve_claimed_socket(
        sdk,
        socket_path,
        pid_file,
        socket_lock,
        std::future::pending(),
    )
    .await
}

/// Resolve once an update has replaced the executable this daemon runs.
/// macOS checks the TCC grants of a daemon left running the old image against
/// an install that is gone, so its permission gate never opens (#7461). The
/// daemon exits instead; launchd or the next client launch starts the new one.
#[cfg(target_os = "macos")]
async fn wait_for_executable_replacement() {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
    loop {
        interval.tick().await;
        if platform_macos::running_image::was_replaced() {
            return;
        }
    }
}

#[cfg(target_os = "macos")]
/// Mark whether the macOS first-launch gate is still waiting for TCC grants.
/// The daemon socket and lifecycle diagnostics remain reachable, but the
/// runtime refuses every tool call with `permissions_pending` until fresh
/// child-process probes confirm grants.
pub fn set_permission_gate_pending(driver: &cua_driver_sdk::CuaDriver, pending: bool) {
    driver.set_awaiting_permissions(pending);
}

#[cfg(target_os = "macos")]
/// Settle the gate after its interactive phase. A pass opens tool calls now.
/// A timeout keeps them gated while `wait_after_timeout` keeps polling on its
/// own thread, so a later grant opens them without a restart.
pub fn settle_permission_gate(
    driver: std::sync::Arc<cua_driver_sdk::CuaDriver>,
    gate_passed: bool,
    wait_after_timeout: impl FnOnce() -> anyhow::Result<()> + Send + 'static,
) -> Option<std::thread::JoinHandle<()>> {
    if gate_passed {
        set_permission_gate_pending(&driver, false);
        return None;
    }
    let poll = std::thread::Builder::new()
        .name("cua-permissions-poll".into())
        .spawn(move || {
            if wait_after_timeout().is_ok() {
                set_permission_gate_pending(&driver, false);
            }
        })
        .expect("spawn permissions poll thread");
    Some(poll)
}

/// A pending gate answers before every other socket refusal (unknown tool,
/// ended session, authorization). Direct socket clients read it as a
/// retryable transport error (`EX_TEMPFAIL`). The MCP proxy forwards tool
/// results, so it gets the structured `permissions_pending` refusal instead.
fn permissions_pending_response(
    request_origin: Option<ToolObservationOrigin>,
    refusal: serde_json::Value,
) -> DaemonResponse {
    if request_origin == Some(ToolObservationOrigin::McpProxy) {
        return DaemonResponse::ok(refusal);
    }
    let message = refusal
        .pointer("/structuredContent/refusal/message")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("permissions_pending")
        .to_owned();
    DaemonResponse::err(message, 75)
}

fn daemon_metadata_response(sdk: &crate::sdk_adapter::SdkAdapter) -> DaemonResponse {
    let mut metadata = cua_driver_core::daemon::current_daemon_metadata();
    metadata.permissions_pending = sdk.permissions_pending_result().is_some();
    DaemonResponse::ok(serde_json::to_value(metadata).expect("daemon metadata is serializable"))
}

fn shutdown_response(request: &DaemonRequest) -> (DaemonResponse, bool) {
    if request.method == "shutdown" {
        return (
            DaemonResponse::ok(serde_json::json!({"shutdown": true})),
            true,
        );
    }
    let expected_pid = request
        .args
        .as_ref()
        .and_then(|args| args.get("expected_pid"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid != 0);
    let Some(expected_pid) = expected_pid else {
        return (
            DaemonResponse::err(
                "shutdown_if_pid requires a positive integer expected_pid",
                64,
            ),
            false,
        );
    };
    let actual_pid = std::process::id();
    if expected_pid != actual_pid {
        return (
            DaemonResponse::err(
                format!("daemon pid mismatch (expected {expected_pid}, found {actual_pid})"),
                1,
            ),
            false,
        );
    }
    (
        DaemonResponse::ok(serde_json::json!({"shutdown": true})),
        true,
    )
}

async fn wait_for_parent_stdin_eof() {
    use tokio::io::AsyncReadExt as _;

    let mut stdin = tokio::io::stdin();
    let mut buffer = [0_u8; 64];
    loop {
        match stdin.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
}

/// Log a failed accept, then pause: accept errors (EMFILE, ENFILE, ECONNABORTED) are transient.
pub(crate) async fn back_off_after_accept_error(
    listener: impl std::fmt::Display,
    error: std::io::Error,
) {
    tracing::warn!("accept on {listener} failed: {error}; retrying");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
}

/// Resolve on SIGTERM, SIGINT or SIGHUP. A signal the launcher left ignored
/// (`nohup`, a background job) stays ignored.
#[cfg(unix)]
fn termination_signal() -> std::io::Result<impl std::future::Future<Output = ()>> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut signals = Vec::new();
    // Embedded hosts keep control of their own signal handlers.
    let kinds = if cua_driver_core::embedded_mode() {
        Vec::new()
    } else {
        vec![
            SignalKind::terminate(),
            SignalKind::interrupt(),
            SignalKind::hangup(),
        ]
    };
    for kind in kinds {
        if !signal_is_ignored(kind.as_raw_value()) {
            signals.push(signal(kind)?);
        }
    }
    Ok(std::future::poll_fn(move |cx| {
        if signals
            .iter_mut()
            .any(|signal| signal.poll_recv(cx).is_ready())
        {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    }))
}

#[cfg(unix)]
pub(crate) fn signal_is_ignored(signal: libc::c_int) -> bool {
    let mut action = std::mem::MaybeUninit::<libc::sigaction>::uninit();
    unsafe {
        libc::sigaction(signal, std::ptr::null(), action.as_mut_ptr()) == 0
            && action.assume_init().sa_sigaction == libc::SIG_IGN
    }
}

/// Resolve on Ctrl+C or Ctrl+Break from the daemon's console.
#[cfg(target_os = "windows")]
fn termination_signal() -> std::io::Result<impl std::future::Future<Output = ()>> {
    // Embedded hosts keep control of their own console handlers.
    let watched = if cua_driver_core::embedded_mode() {
        None
    } else {
        Some((
            tokio::signal::windows::ctrl_c()?,
            tokio::signal::windows::ctrl_break()?,
        ))
    };
    Ok(async move {
        let Some((mut interrupt, mut ctrl_break)) = watched else {
            return std::future::pending().await;
        };
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = ctrl_break.recv() => {}
        }
    })
}

#[cfg(not(any(unix, target_os = "windows")))]
fn termination_signal() -> std::io::Result<std::future::Pending<()>> {
    Ok(std::future::pending())
}

#[cfg(unix)]
fn authenticate_unix_peer(stream: &tokio::net::UnixStream) -> anyhow::Result<()> {
    let credentials = stream
        .peer_cred()
        .map_err(|error| anyhow::anyhow!("read Unix peer credentials: {error}"))?;
    let expected_uid = unsafe { libc::geteuid() };
    authenticate_unix_uid(expected_uid, credentials.uid())
}

#[cfg(unix)]
fn authenticate_unix_uid(expected_uid: u32, actual_uid: u32) -> anyhow::Result<()> {
    if actual_uid != expected_uid {
        anyhow::bail!("reject Unix peer uid {actual_uid} for runtime owned by uid {expected_uid}");
    }
    Ok(())
}

#[cfg(unix)]
fn authenticate_embedded_host_connection(stream: &tokio::net::UnixStream) -> anyhow::Result<()> {
    if !cua_driver_core::embedded_mode() {
        anyhow::bail!("trusted service sessions are disabled for a standalone shared daemon");
    }
    let peer_pid = stream
        .peer_cred()
        .map_err(|error| anyhow::anyhow!("read trusted host peer credentials: {error}"))?
        .pid()
        .ok_or_else(|| anyhow::anyhow!("trusted host peer PID is unavailable"))?;
    let expected_parent = unsafe { libc::getppid() };
    if peer_pid != expected_parent {
        anyhow::bail!(
            "trusted service session peer pid {peer_pid} does not match embedded host pid {expected_parent}"
        );
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn history_cli_executable_path(
    stream: &tokio::net::UnixStream,
) -> anyhow::Result<std::path::PathBuf> {
    use std::os::unix::ffi::OsStringExt as _;

    let peer_pid = stream
        .peer_cred()
        .map_err(|error| anyhow::anyhow!("read history control peer credentials: {error}"))?
        .pid()
        .ok_or_else(|| anyhow::anyhow!("history control peer PID is unavailable"))?;
    let mut buffer = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let length =
        unsafe { libc::proc_pidpath(peer_pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    if length <= 0 {
        anyhow::bail!("history control peer executable path is unavailable");
    }
    let path_length = buffer[..length as usize]
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(length as usize);
    buffer.truncate(path_length);
    Ok(std::path::PathBuf::from(std::ffi::OsString::from_vec(
        buffer,
    )))
}

#[cfg(target_os = "linux")]
fn history_cli_executable_path(
    stream: &tokio::net::UnixStream,
) -> anyhow::Result<std::path::PathBuf> {
    let peer_pid = stream
        .peer_cred()
        .map_err(|error| anyhow::anyhow!("read history control peer credentials: {error}"))?
        .pid()
        .ok_or_else(|| anyhow::anyhow!("history control peer PID is unavailable"))?;
    std::fs::read_link(format!("/proc/{peer_pid}/exe"))
        .map_err(|error| anyhow::anyhow!("history control peer executable is unavailable: {error}"))
}

fn history_cli_authentication_path(
    method: &str,
    executable_path: Option<&std::path::Path>,
) -> Option<std::path::PathBuf> {
    if !matches!(method, "history_control" | "history_relaunch_state") {
        return None;
    }
    executable_path.map(std::path::Path::to_path_buf)
}

async fn authenticate_history_cli_request(
    method: &str,
    executable_path: Option<&std::path::Path>,
) -> bool {
    let Some(executable_path) = history_cli_authentication_path(method, executable_path) else {
        return false;
    };
    tokio::task::spawn_blocking(move || {
        crate::history_runtime::verify_history_cli_executable_path(&executable_path).is_ok()
    })
    .await
    .unwrap_or(false)
}

fn service_authorization_status(trusted_host_connection: bool) -> serde_json::Value {
    let mut status = cua_driver_core::authorization::status_json_with_provider(None);
    if trusted_host_connection {
        let object = status
            .as_object_mut()
            .expect("authorization status is always an object");
        object.insert(
            "session_mode_delegation_enabled".into(),
            serde_json::Value::Bool(true),
        );
        object.insert(
            "session_mode_delegation_ready".into(),
            serde_json::Value::Bool(true),
        );
        object.insert(
            "session_mode_delegation_blocker".into(),
            serde_json::Value::Null,
        );
        object.insert(
            "session_mode_binding".into(),
            serde_json::Value::String("authenticated_embedded_host_connection".into()),
        );
    }
    status
}

#[cfg(all(test, unix))]
mod peer_authentication_tests {
    use super::{
        authenticate_unix_peer, authenticate_unix_uid, history_cli_authentication_path,
        history_relaunch_state_response, shutdown_response, DaemonRequest, ToolObservationOrigin,
    };

    #[tokio::test]
    async fn same_user_unix_peer_is_accepted() {
        let (left, right) = tokio::net::UnixStream::pair().expect("Unix stream pair");
        authenticate_unix_peer(&left).expect("left peer must be current user");
        authenticate_unix_peer(&right).expect("right peer must be current user");
    }

    #[test]
    fn foreign_unix_uid_is_rejected_before_request_parsing() {
        let error = authenticate_unix_uid(501, 502).unwrap_err();
        assert!(error.to_string().contains("reject Unix peer uid 502"));
    }

    #[test]
    fn only_history_methods_select_the_peer_for_authentication() {
        let path = std::path::Path::new("/installed/cua-driver");
        for method in [
            "list",
            "metadata",
            "authorization_status",
            "call",
            "shutdown",
        ] {
            assert_eq!(history_cli_authentication_path(method, Some(path)), None);
        }
        for method in ["history_control", "history_relaunch_state"] {
            assert_eq!(
                history_cli_authentication_path(method, Some(path)).as_deref(),
                Some(path)
            );
            assert_eq!(history_cli_authentication_path(method, None), None);
        }
    }

    #[test]
    fn forged_cli_metadata_does_not_authenticate_history_control() {
        let request = DaemonRequest {
            method: "history_relaunch_state".to_owned(),
            name: None,
            args: None,
            session_id: None,
            observation_origin: Some(ToolObservationOrigin::Direct),
            client_kind: Some(cua_driver_core::daemon::DaemonClientKind::Cli),
        };
        let response = history_relaunch_state_response(&request, false);
        assert!(!response.ok);
        assert_eq!(
            response.error.as_deref(),
            Some("history_relaunch_state_requires_local_cli")
        );
        assert!(history_relaunch_state_response(&request, true).ok);
    }

    fn shutdown_request(expected_pid: serde_json::Value) -> DaemonRequest {
        DaemonRequest {
            method: "shutdown_if_pid".to_owned(),
            name: None,
            args: Some(serde_json::json!({"expected_pid": expected_pid})),
            session_id: None,
            observation_origin: None,
            client_kind: None,
        }
    }

    #[test]
    fn pid_bound_shutdown_accepts_only_the_current_process() {
        let (response, should_shutdown) =
            shutdown_response(&shutdown_request(std::process::id().into()));
        assert!(response.ok);
        assert!(should_shutdown);

        let wrong_pid = if std::process::id() == 1 { 2 } else { 1 };
        let (response, should_shutdown) = shutdown_response(&shutdown_request(wrong_pid.into()));
        assert!(!response.ok);
        assert!(!should_shutdown);
        assert!(response.error.unwrap().contains("daemon pid mismatch"));
    }

    #[test]
    fn pid_bound_shutdown_rejects_malformed_pid() {
        let (response, should_shutdown) =
            shutdown_response(&shutdown_request(serde_json::json!("1")));
        assert!(!response.ok);
        assert!(!should_shutdown);
        assert_eq!(response.exit_code, Some(64));
    }
}

/// Serve on a socket path [`claim_socket`] reserved. Binds `socket_path`,
/// writes `pid_file`, accepts connections, and serves requests until
/// `{"method":"shutdown"}` or `termination` resolves.
///
/// This is `async` and must be called from a tokio runtime.
#[cfg(unix)]
async fn serve_claimed_socket(
    sdk: std::sync::Arc<crate::sdk_adapter::SdkAdapter>,
    socket_path: &str,
    pid_file: Option<&PidFile>,
    // Held until return so a racing launch cannot unlink this daemon's socket.
    socket_lock: Option<std::fs::File>,
    termination: impl std::future::Future<Output = ()>,
) -> anyhow::Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    cua_driver_core::authorization::validate_startup_authorization()?;

    #[cfg(target_os = "linux")]
    platform_linux::recover_orphaned_mpx_devices();

    // Create parent directory.
    if let Some(dir) = std::path::Path::new(socket_path).parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Only a standalone daemon holds a lock. An embedded host owns its path.
    if socket_lock.is_some() {
        remove_stale_socket(socket_path);
    }

    let listener =
        UnixListener::bind(socket_path).map_err(|e| anyhow::anyhow!("bind {socket_path}: {e}"))?;
    secure_local_socket(socket_path)?;
    let bound_socket = socket_identity(socket_path)?;

    // Bind first so a competing launch cannot replay a live daemon's journal.
    #[cfg(target_os = "macos")]
    let _displays = {
        use sha2::{Digest, Sha256};
        let key = Sha256::digest(socket_path.as_bytes());
        let path = crate::bundle::app_paths()
            .state_dir
            .join(format!("parked-windows-{key:x}.json"));
        platform_macos::virtual_display::start_daemon(path)
    };

    eprintln!("Cua Driver daemon listening on {socket_path}");

    // Compare the bound socket itself, not the spelling of its path. Follow a
    // symlinked default socket: clients reach whatever it points at.
    let serves_default_endpoint = || {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(default_socket_path()).is_ok_and(|metadata| {
            SocketIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            } == bound_socket
        })
    };
    let pid_file_path = pid_file.and_then(|pid_file| pid_file.path(serves_default_endpoint));
    if let Some(pid_path) = &pid_file_path {
        if let Some(dir) = std::path::Path::new(pid_path).parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(pid_path, std::process::id().to_string());
    }

    // Shutdown channel.
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let shutdown_tx = std::sync::Arc::new(tokio::sync::Mutex::new(Some(shutdown_tx)));
    let trusted_resume_registry: TrustedResumeRegistry =
        std::sync::Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    let mut connection_tasks = tokio::task::JoinSet::new();
    let parent_liveness = async {
        if cua_driver_core::parent_liveness_stdin_enabled() {
            wait_for_parent_stdin_eof().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(parent_liveness);
    // An embedded host owns this process's lifetime, so only a standalone
    // daemon steps aside for an updated install.
    let executable_replaced = async {
        #[cfg(target_os = "macos")]
        if !cua_driver_core::embedded_mode() {
            wait_for_executable_replacement().await;
            return;
        }
        std::future::pending::<()>().await;
    };
    tokio::pin!(executable_replaced);
    tokio::pin!(termination);

    // Idle-session and recording maintenance is owned by the SDK runtime so
    // direct embedded applications and daemon-backed clients behave alike.
    if let Some(port) = crate::mcp_http::configured_port()? {
        crate::mcp_http::spawn(sdk.clone(), port)?;
    }

    let _envelope_http = match crate::driver_service_http::configured_port()? {
        Some(port) => Some(crate::driver_service_http::start(sdk.clone(), port).await?),
        None => None,
    };

    loop {
        tokio::select! {
            result = listener.accept() => {
                let stream = match result {
                    Ok((stream, _)) => stream,
                    Err(error) => {
                        back_off_after_accept_error(socket_path, error).await;
                        continue;
                    }
                };
                reap_finished_connections(&mut connection_tasks);
                if let Err(error) = authenticate_unix_peer(&stream) {
                    tracing::warn!("service connection rejected before request parsing: {error}");
                    continue;
                }
                let trusted_host_connection =
                    authenticate_embedded_host_connection(&stream).is_ok();
                let history_cli_executable_path = history_cli_executable_path(&stream).ok();
                let reg = sdk.clone();
                let shutdown_tx2 = shutdown_tx.clone();
                let trusted_resume_registry = trusted_resume_registry.clone();

                connection_tasks.spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();

                    // Set ONLY by a `session_begin` on this connection — i.e.
                    // the proxy's persistent control connection. Per-call
                    // connections (call/list/describe) leave this None, so
                    // their immediate EOF triggers NO teardown. When a control
                    // connection EOFs (graceful proxy exit OR kill -9, both
                    // kernel-guaranteed), the post-loop block reaps the session.
                    let mut control_session_id: Option<String> = None;
                    let mut trusted_session: Option<TrustedConnectionSession> = None;

                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: DaemonRequest = match serde_json::from_str(&line) {
                            Ok(r) => r,
                            Err(e) => {
                                let resp = DaemonResponse::err(
                                    format!("JSON parse error: {e}"), 65
                                );
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                                continue;
                            }
                        };

                        let trusted_history_cli_request = authenticate_history_cli_request(
                            &req.method,
                            history_cli_executable_path.as_deref(),
                        ).await;

                        match req.method.as_str() {
                            "mcp_envelope_stream" if control_session_id.is_none() && trusted_session.is_none() => {
                                // Existing local-peer authentication already passed.
                                // Registry and session lifetime belong to this stream.
                                let _ = crate::mcp_envelope::accept(reg.clone(), lines.into_inner(), writer).await;
                                return;
                            }
                            "packed_mcp_stream" if control_session_id.is_none() && trusted_session.is_none() => {
                                // Existing local-peer authentication already passed.
                                // Run the packed/live MCP surface inside the daemon process
                                // so macOS CuaDriver.app preserves TCC grants and native SCK.
                                let grant = req
                                    .args
                                    .as_ref()
                                    .and_then(|args| serde_json::from_value::<crate::live::Grant>(args.clone()).ok())
                                    .unwrap_or_default();
                                let _ = crate::live::accept(reg.clone(), grant, lines.into_inner(), writer).await;
                                return;
                            }
                            "metadata" => {
                                let resp = daemon_metadata_response(&reg);
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "history_relaunch_state" => {
                                let resp = history_relaunch_state_response(
                                    &req,
                                    trusted_history_cli_request,
                                );
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "shutdown" | "shutdown_if_pid" => {
                                let (resp, should_shutdown) = shutdown_response(&req);
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                                if !should_shutdown {
                                    continue;
                                }
                                let mut guard = shutdown_tx2.lock().await;
                                if let Some(tx) = guard.take() {
                                    let _ = tx.send(());
                                }
                                return;
                            }
                            "list" => {
                                // Include full ToolDef (input_schema + annotation
                                // hints + capabilities) so MCP proxy callers can
                                // build a complete `tools/list` response from
                                // one daemon round-trip. Older clients that only
                                // read name/description still work — the extra
                                // fields are ignored.
                                //
                                // `capabilities` is sourced from the centralised
                                // name + concrete-schema resolver so daemon
                                // responses match the core MCP capability contract.
                                let resp = DaemonResponse::ok(reg.daemon_tools_list());
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "describe" => {
                                let name = req.name.as_deref().unwrap_or("");
                                match reg.describe(name) {
                                    Some(description) => {
                                        let resp = DaemonResponse::ok(description);
                                        let _ = writer.write_all(
                                            (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                        ).await;
                                    }
                                    None => {
                                        let resp = DaemonResponse::err(
                                            format!("Unknown tool: {name}"), 64
                                        );
                                        let _ = writer.write_all(
                                            (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                        ).await;
                                    }
                                }
                            }
                            "authorization_status" => {
                                let resp =
                                    DaemonResponse::ok(service_authorization_status(
                                        trusted_host_connection,
                                    ));
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "history_control" => {
                                let resp = history_control_response_async(
                                    reg.clone(),
                                    req,
                                    trusted_history_cli_request,
                                ).await;
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "revoke_authorization" => {
                                let args = req.args.as_ref().unwrap_or(&serde_json::Value::Null);
                                let all = args.get("all").and_then(serde_json::Value::as_bool)
                                    .unwrap_or(false);
                                let session = args.get("session")
                                    .and_then(serde_json::Value::as_str)
                                    .filter(|value| !value.is_empty());
                                let result: Result<serde_json::Value, String> = if all && session.is_none() {
                                    let count = reg.revoke_all_sessions().await;
                                    Ok(serde_json::json!({"revoked": count, "scope": "all"}))
                                } else if !all {
                                    match session {
                                        Some(session) => reg.end_session(session).await.map(|()| {
                                            serde_json::json!({"revoked": 1, "scope": "session"})
                                        }),
                                        None => Err(
                                            "revoke_authorization requires session or all=true"
                                                .to_owned(),
                                        ),
                                    }
                                } else {
                                    Err("revoke_authorization accepts exactly one of session or all=true".to_owned())
                                };
                                let resp = match result {
                                    Ok(value) => DaemonResponse::ok(value),
                                    Err(error) => DaemonResponse::err(error, 64),
                                };
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "call" => {
                                let resp = invoke_daemon_tool(&reg, req).await;
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "trusted_session_begin" => {
                                let resp = if !trusted_host_connection {
                                    DaemonResponse::err(
                                        "trusted service sessions require the original authenticated embedded host connection",
                                        77,
                                    )
                                } else if trusted_session.is_some() {
                                    DaemonResponse::err(
                                        "this accepted connection already owns a trusted session",
                                        65,
                                    )
                                } else {
                                    let options = req.args
                                        .ok_or_else(|| "trusted_session_begin omitted options".to_owned())
                                        .and_then(|value| {
                                            serde_json::from_value(value)
                                                .map_err(|error| format!("invalid trusted session options: {error}"))
                                        });
                                    match options.and_then(|options| {
                                        bind_trusted_connection(
                                            &reg,
                                            options,
                                            format!("trusted-{}", uuid::Uuid::new_v4()),
                                        )
                                    }) {
                                        Ok(connection) => {
                                            let resume_credential =
                                                connection.resume_credential.clone();
                                            trusted_session = Some(connection);
                                            DaemonResponse::ok(serde_json::json!({
                                                "bound": true,
                                                "connection_bound": true,
                                                "resume_credential": resume_credential,
                                            }))
                                        }
                                        Err(error) => DaemonResponse::err(error, 77),
                                    }
                                };
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "trusted_session_resume" => {
                                let resp = if !trusted_host_connection {
                                    DaemonResponse::err(
                                        "trusted service sessions require the original authenticated embedded host connection",
                                        77,
                                    )
                                } else if trusted_session.is_some() {
                                    DaemonResponse::err(
                                        "this accepted connection already owns a trusted session",
                                        65,
                                    )
                                } else {
                                    let credential = req.args
                                        .as_ref()
                                        .and_then(|value| value.get("resume_credential"))
                                        .and_then(serde_json::Value::as_str)
                                        .filter(|value| !value.is_empty());
                                    match credential {
                                        Some(credential) => match resume_trusted_connection(
                                            &reg,
                                            &trusted_resume_registry,
                                            credential,
                                        ).await {
                                            Ok(connection) => {
                                                let rotated = connection.resume_credential.clone();
                                                trusted_session = Some(connection);
                                                DaemonResponse::ok(serde_json::json!({
                                                    "bound": true,
                                                    "connection_bound": true,
                                                    "resume_credential": rotated,
                                                }))
                                            }
                                            Err(error) => DaemonResponse::err(error, 77),
                                        },
                                        None => DaemonResponse::err(
                                            "trusted_session_resume omitted resume credential",
                                            65,
                                        ),
                                    }
                                };
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "trusted_session_call" => {
                                let resp = match trusted_session.as_ref() {
                                    Some(connection) => {
                                        let name = req.name.unwrap_or_default();
                                        let arguments = req.args.unwrap_or_else(|| {
                                            serde_json::Value::Object(serde_json::Map::new())
                                        });
                                        match connection.session.call_tool(name, arguments.to_string()).await {
                                            Ok(result) => match serde_json::from_str(&result.raw_json) {
                                                Ok(value) => DaemonResponse::ok(value),
                                                Err(error) => DaemonResponse::err(
                                                    format!("trusted session returned invalid result: {error}"),
                                                    70,
                                                ),
                                            },
                                            Err(error) => DaemonResponse::err(error.to_string(), 77),
                                        }
                                    }
                                    None => DaemonResponse::err(
                                        "this accepted connection has no trusted session binding",
                                        77,
                                    ),
                                };
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "trusted_session_end" => {
                                let resp = match trusted_session.as_ref() {
                                    Some(connection) => match end_trusted_connection(connection).await {
                                        Ok(()) => {
                                            if let Some(connection) = trusted_session.take() {
                                                connection.session.close();
                                            }
                                            DaemonResponse::ok(serde_json::json!({"closed": true}))
                                        }
                                        Err(error) => DaemonResponse::err(error, 77),
                                    },
                                    None => DaemonResponse::ok(serde_json::json!({"closed": true})),
                                };
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "sessions_list" => {
                                let resp = DaemonResponse::ok(reg.operator_sessions_json());
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "session_begin" => {
                                // The proxy's persistent control connection.
                                // Record the session_id so this connection's EOF
                                // (graceful proxy exit OR kill -9) reaps the
                                // session in the post-loop block below. This is
                                // the ONLY place a connection is marked control;
                                // per-call connections never send this. ACK ok.
                                if let Some(sid) = req.session_id.as_deref() {
                                    control_session_id = Some(sid.to_owned());
                                    active_proxy_sessions()
                                        .lock()
                                        .unwrap()
                                        .insert(sid.to_owned());
                                }
                                let resp = DaemonResponse::ok(
                                    serde_json::json!({"session_begin": true})
                                );
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "session_end" => {
                                // Legacy back-compat: a new-daemon/old-proxy
                                // pairing still sends this explicitly on graceful
                                // stdin EOF. It arrives on a per-call connection
                                // (control_session_id stays None) so it does NOT
                                // double-fire against the EOF reaper, and
                                // fire_session_end is idempotent regardless. New
                                // proxies never send it — the control-connection
                                // EOF is the single teardown path. Always ACK ok.
                                if let Some(sid) = req.session_id.as_deref() {
                                    if reg.end_transport_sessions(sid) == 0 {
                                        if let Err(error) = reg.end_session(sid).await {
                                            tracing::warn!("legacy session_end failed: {error}");
                                        }
                                    }
                                }
                                let resp = DaemonResponse::ok(
                                    serde_json::json!({"session_end": true})
                                );
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            other => {
                                let resp = DaemonResponse::err(
                                    format!("Unknown method: {other}"), 65
                                );
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                        }
                    }

                    // Reader EOF (`while let` exited): the kernel closes the
                    // socket on graceful proxy exit AND on kill -9. If this was
                    // the proxy's persistent control connection, reap the
                    // session now — the reliable ungraceful-death teardown that
                    // the old graceful-only proxy-exit hook could not provide.
                    // Per-call connections leave control_session_id None, so
                    // their (immediate) EOF is a no-op here. fire_session_end is
                    // idempotent, so racing a legacy explicit session_end is
                    // benign.
                    if let Some(sid) = control_session_id {
                        active_proxy_sessions().lock().unwrap().remove(&sid);
                        reg.end_transport_sessions(&sid);
                    }
                    if let Some(connection) = trusted_session {
                        detach_trusted_connection(&trusted_resume_registry, connection).await;
                    }
                });
            }
            _ = &mut shutdown_rx => {
                eprintln!("Cua Driver daemon shutting down.");
                break;
            }
            _ = &mut parent_liveness => {
                eprintln!("Cua Driver embedded host closed its lifetime pipe; shutting down.");
                break;
            }
            _ = &mut executable_replaced => {
                eprintln!(
                    "Cua Driver was updated on disk; shutting down so the next launch runs the new install."
                );
                break;
            }
            _ = &mut termination => {
                eprintln!("Cua Driver daemon received a termination signal; shutting down.");
                break;
            }
        }
    }

    // Accepted connections may still own SDK/session state after the listener
    // stops. Abort and join them before tearing down the SDK runtime.
    connection_tasks.shutdown().await;
    release_active_proxy_sessions();

    // Do not unlink a replacement socket created after this listener was bound.
    remove_owned_socket(socket_path, bound_socket);
    if let Some(pid_path) = &pid_file_path {
        remove_owned_pid_file(pid_path);
    }
    sdk.shutdown()
        .await
        .map_err(|error| anyhow::anyhow!("shut down SDK runtime: {error}"))?;

    Ok(())
}

#[cfg(target_os = "windows")]
unsafe fn security_attrs_from_sddl(
    sddl: &str,
) -> Option<(SecurityAttributesRaw, *mut std::ffi::c_void)> {
    #[link(name = "advapi32")]
    extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            string_security_descriptor: *const u16,
            string_sd_revision: u32,
            security_descriptor: *mut *mut std::ffi::c_void,
            security_descriptor_size: *mut u32,
        ) -> i32;
    }
    let sddl: Vec<u16> = format!("{sddl}\0").encode_utf16().collect();
    let mut sd_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
    let mut sd_size: u32 = 0;
    let ok = ConvertStringSecurityDescriptorToSecurityDescriptorW(
        sddl.as_ptr(),
        1, // SDDL_REVISION_1
        &mut sd_ptr,
        &mut sd_size,
    );
    if ok == 0 || sd_ptr.is_null() {
        return None;
    }
    let attrs = SecurityAttributesRaw {
        n_length: std::mem::size_of::<SecurityAttributesRaw>() as u32,
        lp_security_descriptor: sd_ptr,
        b_inherit_handle: 0,
    };
    Some((attrs, sd_ptr))
}

/// Return the current process token's user SID as an SDDL string. Embedded
/// named pipes use this identity instead of the standalone daemon's historical
/// Everyone DACL.
#[cfg(target_os = "windows")]
unsafe fn current_user_sid_string() -> Option<String> {
    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut std::ffi::c_void,
        attributes: u32,
    }
    #[repr(C)]
    struct TokenUserRaw {
        user: SidAndAttributes,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        fn LocalFree(memory: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    }
    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(
            process: *mut std::ffi::c_void,
            desired_access: u32,
            token: *mut *mut std::ffi::c_void,
        ) -> i32;
        fn GetTokenInformation(
            token: *mut std::ffi::c_void,
            information_class: u32,
            information: *mut std::ffi::c_void,
            information_length: u32,
            return_length: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidW(sid: *mut std::ffi::c_void, string_sid: *mut *mut u16) -> i32;
    }

    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER_CLASS: u32 = 1;
    let mut token = std::ptr::null_mut();
    if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 || token.is_null() {
        return None;
    }
    let mut required = 0_u32;
    let _ = GetTokenInformation(
        token,
        TOKEN_USER_CLASS,
        std::ptr::null_mut(),
        0,
        &mut required,
    );
    if required == 0 {
        let _ = CloseHandle(token);
        return None;
    }
    let mut buffer = vec![0_u8; required as usize];
    let ok = GetTokenInformation(
        token,
        TOKEN_USER_CLASS,
        buffer.as_mut_ptr().cast(),
        required,
        &mut required,
    );
    let _ = CloseHandle(token);
    if ok == 0 {
        return None;
    }
    // GetTokenInformation writes into a byte buffer whose alignment is not
    // guaranteed to match TOKEN_USER. Copy the small header out rather than
    // creating a potentially unaligned reference into the buffer.
    let token_user = std::ptr::read_unaligned(buffer.as_ptr().cast::<TokenUserRaw>());
    let mut string_sid = std::ptr::null_mut();
    if ConvertSidToStringSidW(token_user.user.sid, &mut string_sid) == 0 || string_sid.is_null() {
        return None;
    }
    let length = (0..)
        .find(|&index| *string_sid.add(index) == 0)
        .unwrap_or(0);
    let sid = String::from_utf16_lossy(std::slice::from_raw_parts(string_sid, length));
    let _ = LocalFree(string_sid.cast());
    (!sid.is_empty()).then_some(sid)
}

#[cfg(target_os = "windows")]
unsafe fn named_pipe_client_process_id(pipe: *mut std::ffi::c_void) -> Option<u32> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetNamedPipeClientProcessId(
            pipe: *mut std::ffi::c_void,
            client_process_id: *mut u32,
        ) -> i32;
    }
    let mut client_process_id = 0_u32;
    (GetNamedPipeClientProcessId(pipe, &mut client_process_id) != 0 && client_process_id != 0)
        .then_some(client_process_id)
}

#[cfg(target_os = "windows")]
unsafe fn named_pipe_client_sid(pipe: *mut std::ffi::c_void) -> Option<String> {
    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut std::ffi::c_void,
        attributes: u32,
    }
    #[repr(C)]
    struct TokenUserRaw {
        user: SidAndAttributes,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(
            desired_access: u32,
            inherit_handle: i32,
            process_id: u32,
        ) -> *mut std::ffi::c_void;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        fn LocalFree(memory: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    }
    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(
            process: *mut std::ffi::c_void,
            desired_access: u32,
            token: *mut *mut std::ffi::c_void,
        ) -> i32;
        fn GetTokenInformation(
            token: *mut std::ffi::c_void,
            information_class: u32,
            information: *mut std::ffi::c_void,
            information_length: u32,
            return_length: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidW(sid: *mut std::ffi::c_void, string_sid: *mut *mut u16) -> i32;
    }

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER_CLASS: u32 = 1;
    let client_process_id = named_pipe_client_process_id(pipe)?;
    let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, client_process_id);
    if process.is_null() {
        return None;
    }
    let mut token = std::ptr::null_mut();
    let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token);
    let _ = CloseHandle(process);
    if opened == 0 || token.is_null() {
        return None;
    }
    let mut required = 0_u32;
    let _ = GetTokenInformation(
        token,
        TOKEN_USER_CLASS,
        std::ptr::null_mut(),
        0,
        &mut required,
    );
    if required == 0 {
        let _ = CloseHandle(token);
        return None;
    }
    let mut buffer = vec![0_u8; required as usize];
    let ok = GetTokenInformation(
        token,
        TOKEN_USER_CLASS,
        buffer.as_mut_ptr().cast(),
        required,
        &mut required,
    );
    let _ = CloseHandle(token);
    if ok == 0 {
        return None;
    }
    let token_user = std::ptr::read_unaligned(buffer.as_ptr().cast::<TokenUserRaw>());
    let mut string_sid = std::ptr::null_mut();
    if ConvertSidToStringSidW(token_user.user.sid, &mut string_sid) == 0 || string_sid.is_null() {
        return None;
    }
    let length = (0..)
        .find(|&index| *string_sid.add(index) == 0)
        .unwrap_or(0);
    let sid = String::from_utf16_lossy(std::slice::from_raw_parts(string_sid, length));
    let _ = LocalFree(string_sid.cast());
    (!sid.is_empty()).then_some(sid)
}

#[cfg(target_os = "windows")]
fn named_pipe_sid_is_authorized(expected: Option<&str>, actual: Option<&str>) -> bool {
    matches!((expected, actual), (Some(expected), Some(actual)) if expected.eq_ignore_ascii_case(actual))
}

#[cfg(target_os = "windows")]
fn named_pipe_host_pid_is_authorized(expected: Option<u32>, actual: Option<u32>) -> bool {
    matches!((expected, actual), (Some(expected), Some(actual)) if expected == actual)
}

/// Build the named-pipe ACL for one daemon mode.
///
/// Both service and embedded modes are private to the current user while
/// retaining the low mandatory label needed when host and runtime integrity
/// levels differ. Every accepted instance is additionally checked against the
/// connected client's process token before request parsing.
#[cfg(target_os = "windows")]
unsafe fn build_pipe_security_attrs(
    _embedded: bool,
) -> Option<(SecurityAttributesRaw, *mut std::ffi::c_void)> {
    let sid = current_user_sid_string()?;
    security_attrs_from_sddl(&format!("D:P(A;;GA;;;{sid})S:(ML;;NW;;;LW)"))
}

#[cfg(target_os = "windows")]
#[repr(C)]
struct SecurityAttributesRaw {
    n_length: u32,
    lp_security_descriptor: *mut std::ffi::c_void,
    b_inherit_handle: i32,
}

#[cfg(target_os = "windows")]
async fn serve_claimed_socket(
    sdk: std::sync::Arc<crate::sdk_adapter::SdkAdapter>,
    socket_path: &str,
    pid_file: Option<&PidFile>,
    socket_lock: Option<std::fs::File>,
    termination: impl std::future::Future<Output = ()>,
) -> anyhow::Result<()> {
    use std::os::windows::io::AsRawHandle as _;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::ServerOptions;

    cua_driver_core::authorization::validate_startup_authorization()?;

    // Build the current-user descriptor once and reuse it for every pipe
    // instance. Both service and embedded mode fail closed if the ACL cannot
    // be created; an Everyone ACL would expose the desktop-action endpoint to
    // unrelated local principals.
    let embedded = cua_driver_core::embedded_mode();
    let security_attrs = unsafe { build_pipe_security_attrs(embedded) };
    if security_attrs.is_none() {
        anyhow::bail!("failed to build current-user security descriptor for named pipe");
    }
    // Hold the SD pointer alive for the lifetime of run_serve. We never
    // free it — the daemon process exit reclaims it.
    let sec_attrs_ptr: *mut std::ffi::c_void = match &security_attrs {
        Some((attrs, _sd_ptr)) => attrs as *const _ as *mut _,
        None => std::ptr::null_mut(),
    };

    // Pipe names are case-insensitive.
    let pid_file_path = pid_file.and_then(|pid_file| {
        pid_file.path(|| socket_path.eq_ignore_ascii_case(&default_socket_path()))
    });

    let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let shutdown_tx = std::sync::Arc::new(tokio::sync::Mutex::new(Some(shutdown_tx)));
    let trusted_resume_registry: TrustedResumeRegistry =
        std::sync::Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    let mut connection_tasks = tokio::task::JoinSet::new();
    let parent_liveness = async {
        if cua_driver_core::parent_liveness_stdin_enabled() {
            wait_for_parent_stdin_eof().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(parent_liveness);
    tokio::pin!(termination);

    // Idle-session and recording maintenance is owned by the SDK runtime.
    if let Some(port) = crate::mcp_http::configured_port()? {
        crate::mcp_http::spawn(sdk.clone(), port)?;
    }

    let _envelope_http = match crate::driver_service_http::configured_port()? {
        Some(port) => Some(crate::driver_service_http::start(sdk.clone(), port).await?),
        None => None,
    };

    // A failure to create or connect a later pipe instance must not end the
    // daemon: connections already being served keep their instances, and the
    // next instance usually succeeds. Only the first instance is fatal, since
    // it proves the daemon owns the name. A daemon that cannot recover exits
    // after `PIPE_INSTANCE_FAILURE_LIMIT` consecutive failures so its
    // supervisor can restart it instead of leaving a live PID behind an
    // unreachable pipe.
    let mut first_pipe = true;
    let mut consecutive_failures: u32 = 0;
    let mut fatal_error: Option<anyhow::Error> = None;
    loop {
        if consecutive_failures > 0 {
            if consecutive_failures >= PIPE_INSTANCE_FAILURE_LIMIT {
                fatal_error = Some(anyhow::anyhow!(
                    "named pipe {socket_path}: {consecutive_failures} consecutive pipe instance failures"
                ));
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep(PIPE_INSTANCE_RETRY_DELAY) => {}
                _ = &mut shutdown_rx => {
                    eprintln!("Cua Driver daemon shutting down.");
                    break;
                }
                _ = &mut parent_liveness => {
                    eprintln!("Cua Driver embedded host closed its lifetime pipe; shutting down.");
                    break;
                }
                _ = &mut termination => {
                    eprintln!("Cua Driver daemon received a termination signal; shutting down.");
                    break;
                }
            }
        }

        // All daemons use the current-user descriptor and reserve the pipe
        // name with their first instance. A standalone launch checks for a
        // daemon before it builds its runtime, and a lockless embedded daemon
        // can take the name in between; only the first-instance flag catches
        // that.
        let first_pipe_instance = first_pipe;
        let created = if sec_attrs_ptr.is_null() {
            ServerOptions::new()
                .first_pipe_instance(first_pipe_instance)
                .create(socket_path)
        } else {
            unsafe {
                ServerOptions::new()
                    .first_pipe_instance(first_pipe_instance)
                    .create_with_security_attributes_raw(socket_path, sec_attrs_ptr)
            }
        };
        let server = match created {
            Ok(server) => server,
            Err(error) if first_pipe && error.kind() == std::io::ErrorKind::PermissionDenied => {
                anyhow::bail!(
                    "named pipe {socket_path} is already held by another process; run `cua-driver stop` first ({error})"
                );
            }
            Err(error) if first_pipe => {
                anyhow::bail!("create named pipe {socket_path}: {error}");
            }
            Err(error) => {
                consecutive_failures += 1;
                eprintln!(
                    "Cua Driver: create named pipe {socket_path} failed ({consecutive_failures} consecutive): {error}; retrying"
                );
                continue;
            }
        };
        if first_pipe {
            first_pipe = false;
            // Announce and record the PID only after the name is bound, so a
            // launch that lost the pipe never claims it or overwrites the PID
            // file of the daemon that holds it.
            eprintln!("Cua Driver daemon listening on {socket_path}");
            if let Some(pid_path) = pid_file_path.as_deref() {
                if let Some(dir) = std::path::Path::new(pid_path).parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                let _ = std::fs::write(pid_path, std::process::id().to_string());
            }
        }

        tokio::select! {
            result = server.connect() => {
                if let Err(error) = result {
                    consecutive_failures += 1;
                    eprintln!(
                        "Cua Driver: named pipe connect on {socket_path} failed ({consecutive_failures} consecutive): {error}; recreating the instance"
                    );
                    continue;
                }
                consecutive_failures = 0;
                reap_finished_connections(&mut connection_tasks);
                let expected_sid = unsafe { current_user_sid_string() };
                let client_process_id =
                    unsafe { named_pipe_client_process_id(server.as_raw_handle().cast()) };
                let client_sid = unsafe {
                    named_pipe_client_sid(server.as_raw_handle().cast())
                };
                if !named_pipe_sid_is_authorized(
                    expected_sid.as_deref(),
                    client_sid.as_deref(),
                ) {
                    tracing::warn!(
                        "service named-pipe connection rejected before request parsing"
                    );
                    let _ = server.disconnect();
                    continue;
                }
                let expected_host_process_id = std::env::var("CUA_DRIVER_EMBEDDED_HOST_PID")
                    .ok()
                    .and_then(|value| value.parse::<u32>().ok());
                let trusted_host_connection = embedded
                    && named_pipe_host_pid_is_authorized(
                        expected_host_process_id,
                        client_process_id,
                    );
                let history_cli_executable_path =
                    client_process_id.and_then(platform_windows::history::process_executable_path);

                let reg = sdk.clone();
                let shutdown_tx2 = shutdown_tx.clone();
                let trusted_resume_registry = trusted_resume_registry.clone();

                connection_tasks.spawn(async move {
                    let (reader, mut writer) = tokio::io::split(server);
                    let mut lines = BufReader::new(reader).lines();

                    // See the unix branch: set only by `session_begin` on the
                    // proxy's persistent control connection; drives the post-loop
                    // EOF reaper. Named-pipe peer death surfaces as
                    // ERROR_BROKEN_PIPE on the next read, ending the while-let
                    // loop equally reliably.
                    let mut control_session_id: Option<String> = None;
                    let mut trusted_session: Option<TrustedConnectionSession> = None;

                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: DaemonRequest = match serde_json::from_str(&line) {
                            Ok(r) => r,
                            Err(e) => {
                                let resp = DaemonResponse::err(format!("JSON parse error: {e}"), 65);
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                                continue;
                            }
                        };

                        let trusted_history_cli_request = authenticate_history_cli_request(
                            &req.method,
                            history_cli_executable_path.as_deref(),
                        ).await;

                        match req.method.as_str() {
                            "mcp_envelope_stream" if control_session_id.is_none() && trusted_session.is_none() => {
                                // Same transport-owned receiver as the Unix branch.
                                let _ = crate::mcp_envelope::accept(reg.clone(), lines.into_inner(), writer).await;
                                return;
                            }
                            "packed_mcp_stream" if control_session_id.is_none() && trusted_session.is_none() => {
                                // Same packed/live MCP daemon stream as the Unix branch.
                                let grant = req
                                    .args
                                    .as_ref()
                                    .and_then(|args| serde_json::from_value::<crate::live::Grant>(args.clone()).ok())
                                    .unwrap_or_default();
                                let _ = crate::live::accept(reg.clone(), grant, lines.into_inner(), writer).await;
                                return;
                            }
                            "metadata" => {
                                let resp = daemon_metadata_response(&reg);
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "history_relaunch_state" => {
                                let resp = history_relaunch_state_response(
                                    &req,
                                    trusted_history_cli_request,
                                );
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "shutdown" | "shutdown_if_pid" => {
                                let (resp, should_shutdown) = shutdown_response(&req);
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                                if !should_shutdown {
                                    continue;
                                }
                                let mut guard = shutdown_tx2.lock().await;
                                if let Some(tx) = guard.take() { let _ = tx.send(()); }
                                return;
                            }
                            "list" => {
                                // Include full ToolDef so MCP proxy callers can
                                // build a complete `tools/list` response from
                                // one daemon round-trip. See the unix branch
                                // above for rationale (capabilities map, etc.).
                                let resp = DaemonResponse::ok(reg.daemon_tools_list());
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "describe" => {
                                let name = req.name.as_deref().unwrap_or("");
                                let resp = match reg.describe(name) {
                                    Some(description) => DaemonResponse::ok(description),
                                    None => DaemonResponse::err(format!("Unknown tool: {name}"), 64),
                                };
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "authorization_status" => {
                                let resp =
                                    DaemonResponse::ok(service_authorization_status(
                                        trusted_host_connection,
                                    ));
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "history_control" => {
                                let resp = history_control_response_async(
                                    reg.clone(),
                                    req,
                                    trusted_history_cli_request,
                                ).await;
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "revoke_authorization" => {
                                let args = req.args.as_ref().unwrap_or(&serde_json::Value::Null);
                                let all = args.get("all").and_then(serde_json::Value::as_bool)
                                    .unwrap_or(false);
                                let session = args.get("session")
                                    .and_then(serde_json::Value::as_str)
                                    .filter(|value| !value.is_empty());
                                let result: Result<serde_json::Value, String> = if all && session.is_none() {
                                    let count = reg.revoke_all_sessions().await;
                                    Ok(serde_json::json!({"revoked": count, "scope": "all"}))
                                } else if !all {
                                    match session {
                                        Some(session) => reg.end_session(session).await.map(|()| {
                                            serde_json::json!({"revoked": 1, "scope": "session"})
                                        }),
                                        None => Err(
                                            "revoke_authorization requires session or all=true"
                                                .to_owned(),
                                        ),
                                    }
                                } else {
                                    Err("revoke_authorization accepts exactly one of session or all=true".to_owned())
                                };
                                let resp = match result {
                                    Ok(value) => DaemonResponse::ok(value),
                                    Err(error) => DaemonResponse::err(error, 64),
                                };
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "call" => {
                                let resp = invoke_daemon_tool(&reg, req).await;
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "trusted_session_begin" => {
                                let resp = if !trusted_host_connection {
                                    DaemonResponse::err(
                                        "trusted service sessions require the original authenticated embedded host connection",
                                        77,
                                    )
                                } else if trusted_session.is_some() {
                                    DaemonResponse::err(
                                        "this accepted connection already owns a trusted session",
                                        65,
                                    )
                                } else {
                                    let options = req.args
                                        .ok_or_else(|| "trusted_session_begin omitted options".to_owned())
                                        .and_then(|value| {
                                            serde_json::from_value(value)
                                                .map_err(|error| format!("invalid trusted session options: {error}"))
                                        });
                                    match options.and_then(|options| {
                                        bind_trusted_connection(
                                            &reg,
                                            options,
                                            format!("trusted-{}", uuid::Uuid::new_v4()),
                                        )
                                    }) {
                                        Ok(connection) => {
                                            let resume_credential = connection.resume_credential.clone();
                                            trusted_session = Some(connection);
                                            DaemonResponse::ok(serde_json::json!({
                                                "bound": true,
                                                "connection_bound": true,
                                                "resume_credential": resume_credential,
                                            }))
                                        }
                                        Err(error) => DaemonResponse::err(error, 77),
                                    }
                                };
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "trusted_session_resume" => {
                                let resp = if !trusted_host_connection {
                                    DaemonResponse::err(
                                        "trusted service sessions require the original authenticated embedded host connection",
                                        77,
                                    )
                                } else if trusted_session.is_some() {
                                    DaemonResponse::err(
                                        "this accepted connection already owns a trusted session",
                                        65,
                                    )
                                } else {
                                    let credential = req.args
                                        .as_ref()
                                        .and_then(|value| value.get("resume_credential"))
                                        .and_then(serde_json::Value::as_str)
                                        .filter(|value| !value.is_empty());
                                    match credential {
                                        Some(credential) => match resume_trusted_connection(
                                            &reg,
                                            &trusted_resume_registry,
                                            credential,
                                        ).await {
                                            Ok(connection) => {
                                                let rotated = connection.resume_credential.clone();
                                                trusted_session = Some(connection);
                                                DaemonResponse::ok(serde_json::json!({
                                                    "bound": true,
                                                    "connection_bound": true,
                                                    "resume_credential": rotated,
                                                }))
                                            }
                                            Err(error) => DaemonResponse::err(error, 77),
                                        },
                                        None => DaemonResponse::err(
                                            "trusted_session_resume omitted resume credential",
                                            65,
                                        ),
                                    }
                                };
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "trusted_session_call" => {
                                let resp = match trusted_session.as_ref() {
                                    Some(connection) => {
                                        let name = req.name.unwrap_or_default();
                                        let arguments = req.args.unwrap_or_else(|| {
                                            serde_json::Value::Object(serde_json::Map::new())
                                        });
                                        match connection.session.call_tool(name, arguments.to_string()).await {
                                            Ok(result) => match serde_json::from_str(&result.raw_json) {
                                                Ok(value) => DaemonResponse::ok(value),
                                                Err(error) => DaemonResponse::err(
                                                    format!("trusted session returned invalid result: {error}"),
                                                    70,
                                                ),
                                            },
                                            Err(error) => DaemonResponse::err(error.to_string(), 77),
                                        }
                                    }
                                    None => DaemonResponse::err(
                                        "this accepted connection has no trusted session binding",
                                        77,
                                    ),
                                };
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "trusted_session_end" => {
                                let resp = match trusted_session.as_ref() {
                                    Some(connection) => match end_trusted_connection(connection).await {
                                        Ok(()) => {
                                            if let Some(connection) = trusted_session.take() {
                                                connection.session.close();
                                            }
                                            DaemonResponse::ok(serde_json::json!({"closed": true}))
                                        }
                                        Err(error) => DaemonResponse::err(error, 77),
                                    },
                                    None => DaemonResponse::ok(serde_json::json!({"closed": true})),
                                };
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "sessions_list" => {
                                let resp = DaemonResponse::ok(reg.operator_sessions_json());
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "session_begin" => {
                                // The proxy's persistent control connection (see
                                // the unix branch). Record the session_id so this
                                // pipe instance's EOF / broken-pipe reaps the
                                // session in the post-loop block below. ACK ok.
                                if let Some(sid) = req.session_id.as_deref() {
                                    control_session_id = Some(sid.to_owned());
                                    active_proxy_sessions()
                                        .lock()
                                        .unwrap()
                                        .insert(sid.to_owned());
                                }
                                let resp = DaemonResponse::ok(
                                    serde_json::json!({"session_begin": true})
                                );
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            "session_end" => {
                                // Legacy back-compat (see the unix branch). Per-call
                                // connection; control_session_id stays None so no
                                // EOF double-fire. fire_session_end is idempotent.
                                if let Some(sid) = req.session_id.as_deref() {
                                    if reg.end_transport_sessions(sid) == 0 {
                                        if let Err(error) = reg.end_session(sid).await {
                                            tracing::warn!("legacy session_end failed: {error}");
                                        }
                                    }
                                }
                                let resp = DaemonResponse::ok(
                                    serde_json::json!({"session_end": true})
                                );
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                            other => {
                                let resp = DaemonResponse::err(format!("Unknown method: {other}"), 65);
                                let _ = writer.write_all(
                                    (serde_json::to_string(&resp).unwrap() + "\n").as_bytes()
                                ).await;
                            }
                        }
                    }

                    // Reader EOF / ERROR_BROKEN_PIPE: named-pipe peer death on
                    // graceful proxy exit AND kill -9. Reap the session if this
                    // was the proxy's control connection (see the unix branch for
                    // the full rationale). Per-call connections leave
                    // control_session_id None.
                    if let Some(sid) = control_session_id {
                        active_proxy_sessions().lock().unwrap().remove(&sid);
                        reg.end_transport_sessions(&sid);
                    }
                    if let Some(connection) = trusted_session {
                        detach_trusted_connection(&trusted_resume_registry, connection).await;
                    }
                });
            }
            _ = &mut shutdown_rx => {
                eprintln!("Cua Driver daemon shutting down.");
                break;
            }
            _ = &mut parent_liveness => {
                eprintln!("Cua Driver embedded host closed its lifetime pipe; shutting down.");
                break;
            }
            _ = &mut termination => {
                eprintln!("Cua Driver daemon received a termination signal; shutting down.");
                break;
            }
        }
    }

    // Accepted connections may still own SDK/session state after the listener
    // stops. Abort and join them before tearing down the SDK runtime.
    connection_tasks.shutdown().await;
    release_active_proxy_sessions();

    if let Some(pid_path) = &pid_file_path {
        remove_owned_pid_file(pid_path);
    }
    // The listening instance is gone, so a successor may take the name while
    // this process finishes tearing down.
    drop(socket_lock);
    sdk.shutdown()
        .await
        .map_err(|error| anyhow::anyhow!("shut down SDK runtime: {error}"))?;
    match fatal_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Pause between attempts to replace a named-pipe instance that failed.
#[cfg(target_os = "windows")]
const PIPE_INSTANCE_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(500);

/// Consecutive instance failures (about one minute of retries) after which
/// the daemon gives up and exits.
#[cfg(target_os = "windows")]
const PIPE_INSTANCE_FAILURE_LIMIT: u32 = 120;

#[cfg(all(test, target_os = "windows"))]
mod named_pipe_authentication_tests {
    use super::{named_pipe_host_pid_is_authorized, named_pipe_sid_is_authorized};

    #[test]
    fn missing_or_foreign_sid_is_rejected_before_request_parsing() {
        assert!(!named_pipe_sid_is_authorized(None, Some("S-1-5-21-1")));
        assert!(!named_pipe_sid_is_authorized(Some("S-1-5-21-1"), None));
        assert!(!named_pipe_sid_is_authorized(
            Some("S-1-5-21-1"),
            Some("S-1-5-21-2")
        ));
        assert!(named_pipe_sid_is_authorized(
            Some("S-1-5-21-1"),
            Some("s-1-5-21-1")
        ));
    }

    #[test]
    fn missing_or_foreign_host_pid_cannot_bind_trusted_authority() {
        assert!(!named_pipe_host_pid_is_authorized(None, Some(42)));
        assert!(!named_pipe_host_pid_is_authorized(Some(42), None));
        assert!(!named_pipe_host_pid_is_authorized(None, None));
        assert!(!named_pipe_host_pid_is_authorized(Some(42), Some(43)));
        assert!(named_pipe_host_pid_is_authorized(Some(42), Some(42)));
    }
}

#[cfg(all(test, target_os = "windows"))]
mod pipe_release_tests {
    use super::{
        claim_daemon_lock, is_released, probe_presence, serve_claimed_socket, serving_daemon,
        stop_daemon, AppPaths, DaemonPresence, PidFile, StopOutcome,
    };
    use std::time::Duration;
    use tokio::net::windows::named_pipe::ServerOptions;

    async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        tokio::task::spawn_blocking(f).await.unwrap()
    }

    /// Removes a test pipe's lock file from `%LOCALAPPDATA%` once the test
    /// ends. Declared before the lock, so it drops after the lock closes.
    struct RemoveLockFile(std::path::PathBuf);

    impl Drop for RemoveLockFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_daemon_whose_pipe_never_answers_has_not_released() {
        let pipe = format!(
            r"\\.\pipe\cua-driver-release-{}",
            uuid::Uuid::new_v4().simple()
        );
        let _lock_file = RemoveLockFile(AppPaths::pipe_lock_for(&pipe));
        // One instance that never answers. The first probe connects to it and
        // holds it waiting for a reply, so every later check finds it busy.
        let instance = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe)
            .unwrap();

        // An embedded daemon takes no lock.
        let probe = pipe.clone();
        assert_eq!(
            blocking(move || probe_presence(&probe)).await,
            DaemonPresence::Absent
        );
        let probe = pipe.clone();
        assert!(!blocking(move || is_released(&probe)).await);
        let probe = pipe.clone();
        assert_eq!(blocking(move || serving_daemon(&probe)).await, Some(None));
        let probe = pipe.clone();
        assert_eq!(
            blocking(move || stop_daemon(&probe, Duration::from_millis(300), Duration::ZERO))
                .await
                .unwrap(),
            StopOutcome::StillStarting
        );

        let lock =
            claim_daemon_lock(&AppPaths::pipe_lock_for(&pipe), &pipe, Duration::ZERO).unwrap();
        let probe = pipe.clone();
        assert_eq!(
            blocking(move || probe_presence(&probe)).await,
            DaemonPresence::Starting {
                lock_held: AppPaths::pipe_lock_for(&pipe)
            }
        );
        let probe = pipe.clone();
        assert!(!blocking(move || is_released(&probe)).await);

        // An exiting daemon closes its pipe a moment before it drops its lock.
        drop(instance);
        let probe = pipe.clone();
        assert!(
            blocking(move || {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while !is_released(&probe) {
                    if std::time::Instant::now() >= deadline {
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                true
            })
            .await
        );
        let probe = pipe.clone();
        assert_eq!(blocking(move || serving_daemon(&probe)).await, None);
        drop(lock);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_launch_never_serves_beside_a_pipe_taken_after_its_check() {
        let _guard = crate::test_runtime_lock().lock().await;
        let (_driver, sdk, _calls) = crate::probe_sdk().await;
        let pipe = format!(
            r"\\.\pipe\cua-driver-late-{}",
            uuid::Uuid::new_v4().simple()
        );
        let _lock_file = RemoveLockFile(AppPaths::pipe_lock_for(&pipe));
        // The launch found nothing and claimed its lock; a lockless embedded
        // daemon then takes the name before the launch binds.
        let lock =
            claim_daemon_lock(&AppPaths::pipe_lock_for(&pipe), &pipe, Duration::ZERO).unwrap();
        let _embedded = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe)
            .unwrap();
        // The PID file names the daemon that holds the pipe.
        let pid_dir = tempfile::tempdir().unwrap();
        let pid_file = pid_dir.path().join("daemon.pid");
        std::fs::write(&pid_file, "4242").unwrap();
        let error = tokio::time::timeout(
            Duration::from_secs(10),
            serve_claimed_socket(
                sdk,
                &pipe,
                Some(&PidFile::At(pid_file.to_str().unwrap().to_owned())),
                Some(lock),
                std::future::pending(),
            ),
        )
        .await
        .expect("the launch gives up at once")
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("is already held by another process"),
            "{error}"
        );
        assert_eq!(std::fs::read_to_string(&pid_file).unwrap(), "4242");
    }
}

#[cfg(all(test, target_os = "windows"))]
mod pipe_shutdown_tests {
    use super::{active_proxy_sessions, serve_claimed_socket, PidFile};
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};

    async fn connect(pipe: &str) -> BufReader<NamedPipeClient> {
        for _ in 0..250 {
            if let Ok(client) = ClientOptions::new().open(pipe) {
                return BufReader::new(client);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("daemon never opened {pipe}");
    }

    async fn request(client: &mut BufReader<NamedPipeClient>, line: serde_json::Value) {
        let mut line = line.to_string();
        line.push('\n');
        client.get_mut().write_all(line.as_bytes()).await.unwrap();
        let mut reply = String::new();
        client.read_line(&mut reply).await.unwrap();
        let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["ok"], true, "{reply}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_drains_open_connections_and_releases_proxy_sessions() {
        let _guard = crate::test_runtime_lock().lock().await;
        let (_driver, sdk, _calls) = crate::probe_sdk().await;
        let pipe = format!(
            r"\\.\pipe\cua-driver-drain-{}",
            uuid::Uuid::new_v4().simple()
        );
        let directory = tempfile::tempdir().unwrap();
        let pid_file = directory.path().join("driver.pid");
        let session = format!("drain-{}", uuid::Uuid::new_v4().simple());

        // The Windows serve future is not `Send`, so drive it beside the
        // clients on this task instead of spawning it.
        let pid_file_arg = PidFile::At(pid_file.to_str().unwrap().to_owned());
        let serve = serve_claimed_socket(
            sdk,
            &pipe,
            Some(&pid_file_arg),
            None,
            std::future::pending(),
        );
        let clients = async {
            let mut control = connect(&pipe).await;
            request(
                &mut control,
                serde_json::json!({"method": "session_begin", "session_id": session}),
            )
            .await;
            assert!(active_proxy_sessions().lock().unwrap().contains(&session));
            assert_eq!(
                std::fs::read_to_string(&pid_file).unwrap(),
                std::process::id().to_string()
            );

            let mut stopper = connect(&pipe).await;
            request(&mut stopper, serde_json::json!({"method": "shutdown"})).await;
            control
        };
        let (served, mut control) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(serve, clients)
        })
        .await
        .expect("the daemon exits after shutdown");
        served.unwrap();

        // The control connection was still open; shutdown must have closed it.
        let mut rest = String::new();
        let read = tokio::time::timeout(Duration::from_secs(5), control.read_line(&mut rest))
            .await
            .expect("shutdown closes connections it accepted");
        assert!(matches!(read, Ok(0) | Err(_)), "{read:?} {rest:?}");
        assert!(!active_proxy_sessions().lock().unwrap().contains(&session));
        assert!(!pid_file.exists());
    }
}

#[cfg(not(any(unix, target_os = "windows")))]
async fn serve_claimed_socket(
    _sdk: std::sync::Arc<crate::sdk_adapter::SdkAdapter>,
    _socket_path: &str,
    _pid_file: Option<&PidFile>,
    _socket_lock: Option<std::fs::File>,
    _termination: impl std::future::Future<Output = ()>,
) -> anyhow::Result<()> {
    anyhow::bail!("cua-driver serve is not supported on this platform");
}

// ── CLI helpers ───────────────────────────────────────────────────────────────

/// Names the descriptor of the socket lock a disclaimed relaunch inherits
/// from the `serve` process that claimed the socket.
#[cfg(target_os = "macos")]
pub const INHERITED_SOCKET_LOCK_FD_ENV: &str = "CUA_DRIVER_RS_INHERITED_SOCKET_LOCK_FD";

/// Take over the socket lock the launching process passed down, if the named
/// descriptor is this socket's lock file and its lock is ours to hold.
#[cfg(target_os = "macos")]
fn adopt_inherited_socket_lock(socket_path: &str) -> Option<std::fs::File> {
    use std::os::fd::FromRawFd as _;
    use std::os::unix::fs::MetadataExt as _;
    let fd: libc::c_int = crate::env_vars::var(INHERITED_SOCKET_LOCK_FD_ENV)?
        .parse()
        .ok()?;
    if fd < 0 {
        return None;
    }
    let expected = std::fs::metadata(AppPaths::pipe_lock_for(socket_path)).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } != 0 {
        return None;
    }
    let stat = unsafe { stat.assume_init() };
    if stat.st_dev as u64 != expected.dev() || stat.st_ino != expected.ino() {
        return None;
    }
    // Close it on exec before anything else can spawn, so tools and helpers
    // never inherit the lock.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } != 0 {
        return None;
    }
    // SAFETY: the descriptor is open on the lock file, which nothing else in
    // this process has opened yet.
    let lock = unsafe { std::fs::File::from_raw_fd(fd) };
    // Succeeds only while this open file already holds the lock or nobody does.
    lock.try_lock().ok()?;
    Some(lock)
}

/// The daemon a launch onto `socket_path` must not start beside, with the
/// pid it reports when it answers. An endpoint that is still held counts too:
/// an embedded daemon holds no lock and may answer late, and a launch would
/// otherwise clear its Unix socket or open instances of its Windows pipe.
fn serving_daemon(socket_path: &str) -> Option<Option<u32>> {
    let presence = probe_presence(socket_path);
    match presence {
        DaemonPresence::Serving { pid, .. } => Some(Some(pid)),
        _ if endpoint_still_held(socket_path, &presence) => Some(None),
        _ => None,
    }
}

/// Refuse a launch onto a socket another daemon serves, then claim the
/// socket for this process. Exits on refusal.
pub fn claim_socket_for_launch(socket_path: &str) -> Option<std::fs::File> {
    #[cfg(target_os = "macos")]
    if let Some(lock) = adopt_inherited_socket_lock(socket_path) {
        return Some(lock);
    }
    if let Some(pid) = serving_daemon(socket_path) {
        eprintln!("{}", already_running_message(socket_path, pid));
        std::process::exit(1);
    }
    match claim_socket(socket_path) {
        Ok(lock) => lock,
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    }
}

/// `cua-driver serve` implementation, on a socket [`claim_socket_for_launch`]
/// claimed.
pub fn run_serve_cmd(
    driver: std::sync::Arc<cua_driver_sdk::CuaDriver>,
    socket_path: &str,
    pid_file: PidFile,
    socket_lock: Option<std::fs::File>,
) {
    let socket_path = socket_path.to_owned();

    // Session-0 warning banner (Windows). The daemon runs fine in services
    // / SSH contexts for tools that don't touch the desktop, but every
    // window-driving tool (click, type_text, get_window_state, get_desktop_state,
    // list_windows, launch_app for UWP) will fail or return empty when
    // invoked from this daemon. Surfacing this at startup saves users
    // hours of debugging tools that are working as designed.
    #[cfg(target_os = "windows")]
    {
        if matches!(platform_windows::diagnostics::current_session_id(), Some(0),) {
            eprintln!(
                "WARNING: cua-driver serve is starting in Session 0 (services). \
                 Window-driving tools — click, type_text, get_window_state, \
                 get_desktop_state, list_windows, and UWP launches — need an \
                 attached interactive desktop and will fail or return empty \
                 here. Re-run from an interactive logon (RDP, console, or a \
                 scheduled task in the user's session) for the GUI tools to \
                 function. Non-GUI tools (list_apps for Win32, get_config, \
                 doctor, etc.) work normally."
            );
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    let sdk = match rt.block_on(crate::sdk_adapter::SdkAdapter::load(driver)) {
        Ok(sdk) => sdk,
        Err(error) => {
            eprintln!("cua-driver serve error: {error}");
            std::process::exit(1);
        }
    };
    let result = rt.block_on(async {
        let termination = termination_signal()
            .map_err(|error| anyhow::anyhow!("watch termination signals: {error}"))?;
        serve_claimed_socket(sdk, &socket_path, Some(&pid_file), socket_lock, termination).await
    });
    rt.shutdown_timeout(std::time::Duration::from_secs(30));
    cua_driver_core::session_authorization::release_configured_registry_for_shutdown();
    cua_driver_core::session::release_process_state_for_shutdown();
    if let Err(e) = result {
        eprintln!("cua-driver serve error: {e}");
        std::process::exit(1);
    }
}

/// How long `stop` waits for a starting daemon to answer before it gives up.
const STOP_STARTING_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long `stop` keeps looking when it finds no daemon. A `serve` process
/// that has just started takes a moment to reach its claim on the socket.
const STOP_ABSENT_SETTLE: std::time::Duration = std::time::Duration::from_millis(500);

#[derive(Debug, PartialEq, Eq)]
enum StopOutcome {
    Stopped,
    NotRunning(DaemonPresence),
    StillStarting,
}

/// Ask the daemon on `socket_path` to shut down. A launch that holds the lock
/// but does not answer yet is waited for, then stopped, so `stop` never says
/// "not running" while a daemon is coming up.
fn stop_daemon(
    socket_path: &str,
    starting_wait: std::time::Duration,
    absent_settle: std::time::Duration,
) -> anyhow::Result<StopOutcome> {
    let started = std::time::Instant::now();
    loop {
        let waited = started.elapsed();
        let presence = probe_presence(socket_path);
        // A daemon that does not answer yet holds the lock or still holds
        // its endpoint; an embedded daemon takes no lock.
        let not_answering = matches!(presence, DaemonPresence::Starting { .. })
            || endpoint_still_held(socket_path, &presence);
        match presence {
            DaemonPresence::Serving { .. } => break,
            _ if not_answering && waited < starting_wait => {}
            _ if not_answering => return Ok(StopOutcome::StillStarting),
            DaemonPresence::Absent | DaemonPresence::Stale { .. } if waited < absent_settle => {}
            presence => return Ok(StopOutcome::NotRunning(presence)),
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let req = DaemonRequest {
        method: "shutdown".into(),
        name: None,
        args: None,
        session_id: None,
        observation_origin: None,
        client_kind: None,
    };
    send_request(socket_path, &req)?;
    Ok(StopOutcome::Stopped)
}

/// Whether a probe that found no daemon answering still sees its endpoint
/// held: on Windows any instance of its pipe, free or busy; on Unix a socket
/// that still accepts connections, reached directly or through a symlink. An
/// embedded daemon takes no lock, so this is the only sign of one that
/// answers late.
fn endpoint_still_held(socket_path: &str, presence: &DaemonPresence) -> bool {
    let _ = socket_path;
    match presence {
        DaemonPresence::Serving { .. } => false,
        #[cfg(unix)]
        DaemonPresence::Stale { .. } => socket_accepts(socket_path),
        #[cfg(unix)]
        DaemonPresence::Absent => {
            std::fs::metadata(socket_path).is_ok_and(|metadata| {
                std::os::unix::fs::FileTypeExt::is_socket(&metadata.file_type())
            }) && socket_accepts(socket_path)
        }
        #[cfg(target_os = "windows")]
        _ => named_pipe_exists(socket_path),
        #[cfg(not(target_os = "windows"))]
        _ => false,
    }
}

/// How often [`socket_accepts`] tries before it takes refusals as a dead
/// listener, and how long it waits between tries.
#[cfg(unix)]
const SOCKET_PROBE_ATTEMPTS: u32 = 5;
#[cfg(unix)]
const SOCKET_PROBE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

/// Whether something still listens on the Unix socket at `socket_path`. Only
/// refusal on every try, or a missing path, counts as no listener: macOS also
/// refuses while a live listener's accept queue is full, and any other error,
/// such as a full queue on Linux, is no proof the listener is gone. No try
/// waits on the listener.
#[cfg(unix)]
fn socket_accepts(socket_path: &str) -> bool {
    for attempt in 0..SOCKET_PROBE_ATTEMPTS {
        match cua_driver_core::ipc::try_connect_unix(socket_path) {
            Ok(_) => return true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {}
            Err(_) => return true,
        }
        if attempt + 1 < SOCKET_PROBE_ATTEMPTS {
            std::thread::sleep(SOCKET_PROBE_INTERVAL);
        }
    }
    false
}

/// `cua-driver stop` implementation.
pub fn run_stop_cmd(socket_path: &str) {
    match stop_daemon(socket_path, STOP_STARTING_WAIT, STOP_ABSENT_SETTLE) {
        Ok(StopOutcome::Stopped) => wait_for_release(socket_path),
        Ok(StopOutcome::NotRunning(presence)) => {
            report_not_serving(socket_path, presence);
            std::process::exit(1);
        }
        Ok(StopOutcome::StillStarting) => {
            eprintln!(
                "Cua Driver daemon on {socket_path} is still starting after {}s; run `cua-driver stop` again",
                STOP_STARTING_WAIT.as_secs()
            );
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("stop: {e}");
            std::process::exit(1);
        }
    }
}

/// Whether the daemon has let go of `socket_path`: it no longer answers and
/// no longer has its socket bound. An exiting daemon keeps its lock a moment
/// after it removes its socket, so a held lock alone does not count. A
/// named pipe vanishes with its last server, so on Windows the pipe decides:
/// a daemon with any instance of its pipe left, free or busy, has not let go,
/// whether or not it holds a lock and even when its reply to the probe is late.
fn is_released(socket_path: &str) -> bool {
    match probe_presence(socket_path) {
        DaemonPresence::Serving { .. } => false,
        #[cfg(unix)]
        DaemonPresence::Starting { .. } => std::fs::symlink_metadata(socket_path).is_err(),
        #[cfg(unix)]
        presence @ (DaemonPresence::Stale { .. } | DaemonPresence::Absent) => {
            !endpoint_still_held(socket_path, &presence)
        }
        #[cfg(target_os = "windows")]
        DaemonPresence::Absent | DaemonPresence::Stale { .. } | DaemonPresence::Starting { .. } => {
            !named_pipe_exists(socket_path)
        }
        #[cfg(not(any(unix, target_os = "windows")))]
        DaemonPresence::Absent | DaemonPresence::Stale { .. } | DaemonPresence::Starting { .. } => {
            true
        }
    }
}

/// Poll until the daemon stops responding (up to 2 seconds); exit 1 otherwise.
pub(crate) fn wait_for_release(socket_path: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        if is_released(socket_path) {
            // Swift's `stop` exits silently on success (no stdout
            // line) — match that for byte-for-byte parity.
            return;
        }
        if std::time::Instant::now() >= deadline {
            eprintln!("Cua Driver daemon did not release socket within 2s");
            std::process::exit(1);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// `cua-driver status` implementation. The PID comes from the file named by
/// `--pid-file` when given, else from the daemon serving `socket_path`.
pub fn run_status_cmd(socket_path: &str, pid_file_path: Option<&str>) {
    let presence = probe_presence(socket_path);
    if let DaemonPresence::Serving { gate, pid } = presence {
        let request = DaemonRequest {
            method: "authorization_status".to_owned(),
            name: None,
            args: None,
            session_id: None,
            observation_origin: Some(ToolObservationOrigin::Direct),
            client_kind: None,
        };
        let response = send_request(socket_path, &request);
        if let Err(error) = &response {
            eprintln!("Cua Driver daemon endpoint exists but is not reachable");
            eprintln!("  socket: {socket_path}");
            eprintln!("  error: {error}");
            #[cfg(target_os = "windows")]
            eprintln!(
                "  hint: the named pipe accepts only the Windows account that owns the daemon. \
                 Run `whoami /user` in this shell and in the interactive desktop; the SIDs must match."
            );
            std::process::exit(1);
        }
        println!("Cua Driver daemon is running");
        println!("  socket: {socket_path}");
        match pid_file_path {
            Some(path) => match read_pid_file(path) {
                Some(pid) => println!("  pid: {pid}"),
                None => println!("  pid: unknown (no pid file)"),
            },
            None => println!("  pid: {pid}"),
        }
        match gate {
            ToolGate::Open => println!("  tool calls: open"),
            ToolGate::PermissionsPending => println!(
                "  tool calls: waiting for permissions (every tool call returns permissions_pending; run `cua-driver permissions grant`)"
            ),
        }
        if let Ok(response) = response {
            if let Some(status) = response.result {
                println!(
                    "  permission mode: {} ({})",
                    status["permission_mode"].as_str().unwrap_or("invalid"),
                    status["permission_mode_source"]
                        .as_str()
                        .unwrap_or("unknown source")
                );
                println!(
                    "  user policy: configured={}, active={}, valid={}",
                    status["user_policy_configured"].as_bool().unwrap_or(false),
                    status["user_policy_active"].as_bool().unwrap_or(false),
                    status["user_policy_valid"].as_bool().unwrap_or(false),
                );
                if let Some(hash) = status["user_policy_sha256"].as_str() {
                    println!("  user policy sha256: {hash}");
                }
                println!(
                    "  managed policy: configured={}, active={}, valid={}",
                    status["managed_policy_configured"]
                        .as_bool()
                        .unwrap_or(false),
                    status["managed_policy_active"].as_bool().unwrap_or(false),
                    status["managed_policy_valid"].as_bool().unwrap_or(false),
                );
                if let Some(hash) = status["managed_policy_sha256"].as_str() {
                    println!("  managed policy sha256: {hash}");
                }
                println!(
                    "  authorization host: {} ({})",
                    status["authorization_host"]
                        .as_str()
                        .unwrap_or("unavailable"),
                    status["authorization_host_assurance"]
                        .as_str()
                        .unwrap_or("unavailable")
                );
                println!(
                    "  capability manifest: configured={}, approved_at_startup={}, valid={}",
                    status["capability_manifest_configured"]
                        .as_bool()
                        .unwrap_or(false),
                    status["capability_manifest_approved_at_startup"]
                        .as_bool()
                        .unwrap_or(false),
                    status["capability_manifest_valid"]
                        .as_bool()
                        .unwrap_or(false),
                );
                if let Some(manifest) = status["capability_manifest"].as_object() {
                    println!(
                        "  capability manifest sha256: {}",
                        manifest
                            .get("sha256")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("unknown")
                    );
                }
            }
        }
    } else {
        report_not_serving(socket_path, presence);
        std::process::exit(1);
    }
}

/// Explain why nothing answers on `socket_path`.
fn report_not_serving(socket_path: &str, presence: DaemonPresence) {
    match &presence {
        DaemonPresence::Starting { lock_held } => {
            eprintln!("Cua Driver daemon is starting");
            eprintln!("  socket: {socket_path}");
            eprintln!("  lock held: {}", lock_held.display());
        }
        DaemonPresence::Stale { .. } if endpoint_still_held(socket_path, &presence) => {
            eprintln!("Cua Driver daemon endpoint exists but is not answering");
            eprintln!("  socket: {socket_path}");
        }
        DaemonPresence::Stale { socket_file } => {
            eprintln!("Cua Driver daemon is not running");
            eprintln!(
                "  stale socket file: {} (the next launch clears it)",
                socket_file.display()
            );
        }
        DaemonPresence::Absent | DaemonPresence::Serving { .. } => {
            if endpoint_still_held(socket_path, &presence) {
                eprintln!("Cua Driver daemon endpoint exists but is not answering");
                eprintln!("  socket: {socket_path}");
                return;
            }
            eprintln!("Cua Driver daemon is not running");
            #[cfg(unix)]
            if std::fs::symlink_metadata(socket_path).is_ok_and(|metadata| {
                !std::os::unix::fs::FileTypeExt::is_socket(&metadata.file_type())
            }) {
                eprintln!(
                    "  {socket_path} exists and is not a socket; a launch cannot bind there until it is moved"
                );
            }
        }
    }
}

/// `cua-driver sessions list` implementation. This is an operator surface,
/// not an MCP tool: the daemon returns only content-free lifecycle metadata
/// and redacts transport ownership to a short correlation id.
pub fn run_sessions_list_cmd(socket_path: &str, json: bool) {
    let request = DaemonRequest {
        method: "sessions_list".to_owned(),
        name: None,
        args: None,
        session_id: None,
        observation_origin: Some(ToolObservationOrigin::Direct),
        client_kind: None,
    };
    match send_request(socket_path, &request) {
        Ok(response) if response.ok => {
            let result = response
                .result
                .unwrap_or_else(|| serde_json::json!({"sessions": [], "count": 0}));
            if json {
                println!("{}", serde_json::to_string(&result).unwrap());
                return;
            }
            let sessions = result
                .get("sessions")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default();
            if sessions.is_empty() {
                println!("No live sessions.");
                return;
            }
            println!("STATE\tTRANSPORT\tCLIENT\tSESSION\tOWNER\tIDLE");
            for session in sessions {
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}s",
                    session["state"].as_str().unwrap_or("unknown"),
                    session["transport"].as_str().unwrap_or("unknown"),
                    session["client_kind"].as_str().unwrap_or("unknown"),
                    session["session"].as_str().unwrap_or("(implicit)"),
                    session["owner_short_id"].as_str().unwrap_or("unknown"),
                    session["idle_seconds"].as_u64().unwrap_or(0),
                );
            }
        }
        Ok(response) => {
            eprintln!(
                "{}",
                response
                    .error
                    .unwrap_or_else(|| "session listing failed".to_owned())
            );
            std::process::exit(response.exit_code.unwrap_or(1));
        }
        Err(error) => {
            eprintln!("session listing failed: {error}");
            std::process::exit(1);
        }
    }
}

/// Revoke one authorization/session scope or every live scope. This local
/// control is intentionally deny-only and never accepts a grant token.
pub fn run_revoke_cmd(socket_path: &str, session: Option<&str>, all: bool) {
    let request = DaemonRequest {
        method: "revoke_authorization".to_owned(),
        name: None,
        args: Some(if all {
            serde_json::json!({"all": true})
        } else {
            serde_json::json!({"session": session})
        }),
        session_id: None,
        observation_origin: Some(ToolObservationOrigin::Direct),
        client_kind: None,
    };
    match send_request(socket_path, &request) {
        Ok(response) if response.ok => {
            let result = response.result.unwrap_or_default();
            println!(
                "Revoked {} authorization scope(s).",
                result["revoked"].as_u64().unwrap_or(0)
            );
        }
        Ok(response) => {
            eprintln!(
                "{}",
                response
                    .error
                    .unwrap_or_else(|| "authorization revocation failed".to_owned())
            );
            std::process::exit(response.exit_code.unwrap_or(1));
        }
        Err(error) => {
            eprintln!("authorization revocation failed: {error}");
            std::process::exit(1);
        }
    }
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod daemon_ownership_tests {
    #[test]
    fn a_second_daemon_cannot_take_a_held_lock() {
        let directory = tempfile::tempdir().unwrap();
        let lock_path = directory.path().join("driver.lock");
        let wait = std::time::Duration::ZERO;
        let first = super::claim_daemon_lock(&lock_path, "pipe", wait).unwrap();

        let second = super::claim_daemon_lock(&lock_path, "pipe", wait);

        assert!(second.unwrap_err().to_string().contains("already running"));
        drop(first);
        assert!(super::claim_daemon_lock(&lock_path, "pipe", wait).is_ok());
    }

    #[test]
    fn a_waiting_daemon_takes_the_lock_once_it_is_released() {
        let directory = tempfile::tempdir().unwrap();
        let lock_path = directory.path().join("driver.lock");
        let first = super::claim_daemon_lock(&lock_path, "pipe", Default::default()).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            drop(first);
        });

        let second =
            super::claim_daemon_lock(&lock_path, "pipe", std::time::Duration::from_secs(5));

        release.join().unwrap();
        assert!(second.is_ok());
    }

    #[test]
    fn exit_keeps_a_pid_file_owned_by_another_daemon() {
        let directory = tempfile::tempdir().unwrap();
        let pid_file = directory.path().join("driver.pid");
        let pid_file = pid_file.to_str().unwrap();
        let other = std::process::id().wrapping_add(1);
        std::fs::write(pid_file, other.to_string()).unwrap();

        super::remove_owned_pid_file(pid_file);
        assert_eq!(super::read_pid_file(pid_file), Some(other));

        std::fs::write(pid_file, std::process::id().to_string()).unwrap();
        super::remove_owned_pid_file(pid_file);
        assert!(!std::path::Path::new(pid_file).exists());
    }
}

#[cfg(all(test, unix))]
mod socket_tests {
    #[test]
    fn wait_for_release_accepts_an_absent_socket() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("absent.sock");
        super::wait_for_release(socket.to_str().unwrap());
    }

    use super::{remove_owned_socket, secure_local_socket, socket_identity};
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn every_local_service_socket_is_forced_private() {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("driver.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o770)).unwrap();

        secure_local_socket(socket.to_str().unwrap()).unwrap();
        assert_eq!(
            std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn a_second_standalone_launch_cannot_take_a_held_socket() {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("driver.sock");
        let socket = socket.to_str().unwrap();
        let first = super::claim_standalone_socket(socket, std::time::Duration::ZERO).unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(socket).unwrap();

        let second = super::claim_standalone_socket(socket, std::time::Duration::ZERO);

        assert!(second.unwrap_err().to_string().contains("already running"));
        assert!(std::path::Path::new(socket).exists());
        drop(first);
        assert!(super::claim_standalone_socket(socket, std::time::Duration::ZERO).is_ok());
    }

    #[test]
    fn only_a_stale_socket_is_cleared_and_only_after_the_claim() {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("driver.sock");
        let path = socket.to_str().unwrap();
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());

        let lock = super::claim_standalone_socket(path, std::time::Duration::ZERO).unwrap();
        assert!(socket.exists(), "claiming alone must not unlink");
        super::remove_stale_socket(path);
        assert!(!socket.exists());

        std::fs::write(&socket, "not a socket").unwrap();
        super::remove_stale_socket(path);
        assert!(socket.exists());
        drop(lock);
    }

    #[test]
    fn cleanup_preserves_a_replacement_socket() {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("driver.sock");
        let first = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let first_identity = socket_identity(socket.to_str().unwrap()).unwrap();
        std::fs::remove_file(&socket).unwrap();
        let _replacement = std::os::unix::net::UnixListener::bind(&socket).unwrap();

        remove_owned_socket(socket.to_str().unwrap(), first_identity);

        assert!(socket.exists());
        drop(first);
    }
}

#[cfg(all(test, unix))]
mod presence_tests {
    use super::{
        claim_daemon_lock, claim_socket, is_released, probe_presence, remove_stale_socket,
        run_serve, send_request, serve_claimed_socket, serving_daemon, stop_daemon, AppPaths,
        DaemonPresence, DaemonRequest, StopOutcome, ToolGate,
    };
    use std::time::Duration;

    fn unique_socket(tag: &str) -> String {
        format!(
            "/tmp/cua-driver-{tag}-{}-{}.sock",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        )
    }

    async fn presence(socket: &str) -> DaemonPresence {
        let socket = socket.to_owned();
        tokio::task::spawn_blocking(move || probe_presence(&socket))
            .await
            .unwrap()
    }

    async fn wait_until_serving(socket: &str) -> DaemonPresence {
        for _ in 0..250 {
            let presence = presence(socket).await;
            if matches!(presence, DaemonPresence::Serving { .. }) {
                return presence;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("daemon on {socket} never answered");
    }

    #[test]
    fn a_dead_daemons_socket_reads_as_stale_and_released() {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("driver.sock");
        let path = socket.to_str().unwrap();
        assert_eq!(probe_presence(path), DaemonPresence::Absent);

        std::fs::write(&socket, "not a socket").unwrap();
        assert_eq!(probe_presence(path), DaemonPresence::Absent);
        std::fs::remove_file(&socket).unwrap();

        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());

        assert_eq!(
            probe_presence(path),
            DaemonPresence::Stale {
                socket_file: socket.clone()
            }
        );
        assert!(is_released(path));
        // The probe released the lock it tried, so a launch can take it.
        let lock = claim_daemon_lock(&AppPaths::pipe_lock_for(path), path, Duration::ZERO).unwrap();
        assert_eq!(
            probe_presence(path),
            DaemonPresence::Starting {
                lock_held: AppPaths::pipe_lock_for(path)
            }
        );
        assert!(!is_released(path));
        drop(lock);
    }

    #[test]
    fn a_listening_socket_that_never_answers_is_held_not_stale() {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("driver.sock");
        let path = socket.to_str().unwrap();
        // An embedded daemon takes no lock and may answer late.
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert!(matches!(probe_presence(path), DaemonPresence::Stale { .. }));
        assert!(!is_released(path));
        assert_eq!(serving_daemon(path), Some(None));
        assert_eq!(
            stop_daemon(path, Duration::from_millis(300), Duration::ZERO).unwrap(),
            StopOutcome::StillStarting
        );
        remove_stale_socket(path);
        assert!(
            socket.exists(),
            "a socket that still listens is never cleared"
        );

        drop(listener);
        assert!(is_released(path));
        assert_eq!(serving_daemon(path), None);
    }

    #[test]
    fn a_symlink_to_a_socket_that_never_answers_is_held() {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let target = directory.path().join("target.sock");
        let socket = directory.path().join("driver.sock");
        let path = socket.to_str().unwrap();
        let listener = std::os::unix::net::UnixListener::bind(&target).unwrap();
        std::os::unix::fs::symlink(&target, &socket).unwrap();
        assert_eq!(probe_presence(path), DaemonPresence::Absent);
        assert!(!is_released(path));
        assert_eq!(serving_daemon(path), Some(None));

        drop(listener);
        assert!(is_released(path));
        assert_eq!(serving_daemon(path), None);
    }

    #[test]
    fn a_fifo_at_the_lock_path_never_blocks_a_probe() {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("driver.sock");
        let path = socket.to_str().unwrap().to_owned();
        let fifo = std::ffi::CString::new(
            AppPaths::pipe_lock_for(&path)
                .into_os_string()
                .into_encoded_bytes(),
        )
        .unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let (presence_tx, presence_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = presence_tx.send(probe_presence(&path));
        });
        assert_eq!(
            presence_rx.recv_timeout(Duration::from_secs(10)).unwrap(),
            DaemonPresence::Absent
        );
    }

    /// A Unix listener with a backlog of zero, so one pending connection
    /// fills its accept queue.
    #[cfg(target_os = "linux")]
    fn listen_with_no_backlog(socket: &std::path::Path) -> std::os::fd::OwnedFd {
        use std::os::fd::FromRawFd as _;
        use std::os::unix::ffi::OsStrExt as _;
        let path = socket.as_os_str().as_bytes();
        unsafe {
            let raw = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
            assert!(raw >= 0, "socket: {}", std::io::Error::last_os_error());
            let listener = std::os::fd::OwnedFd::from_raw_fd(raw);
            let mut address: libc::sockaddr_un = std::mem::zeroed();
            address.sun_family = libc::AF_UNIX as libc::sa_family_t;
            for (slot, byte) in address.sun_path.iter_mut().zip(path) {
                *slot = libc::c_char::from_ne_bytes([*byte]);
            }
            let length = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
            assert_eq!(
                libc::bind(raw, (&address as *const libc::sockaddr_un).cast(), length),
                0,
                "bind: {}",
                std::io::Error::last_os_error()
            );
            assert_eq!(libc::listen(raw, 0), 0);
            listener
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_listener_with_a_full_accept_queue_is_held_and_never_blocks_a_probe() {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("driver.sock");
        let path = socket.to_str().unwrap();
        let listener = listen_with_no_backlog(&socket);
        let mut pending = Vec::new();
        let full = loop {
            match cua_driver_core::ipc::try_connect_unix(path) {
                Ok(stream) => pending.push(stream),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break true,
                Err(error) => panic!("connect: {error}"),
            }
            if pending.len() > 16 {
                break false;
            }
        };
        assert!(full, "the accept queue never filled");

        let started = std::time::Instant::now();
        assert!(matches!(probe_presence(path), DaemonPresence::Stale { .. }));
        assert!(!is_released(path));
        assert_eq!(serving_daemon(path), Some(None));
        remove_stale_socket(path);
        assert!(
            socket.exists(),
            "a socket that still listens is never cleared"
        );
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "probing a full accept queue took {:?}",
            started.elapsed()
        );

        drop(pending);
        drop(listener);
        assert!(is_released(path));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_relaunch_adopts_only_the_lock_its_launcher_holds() {
        use super::{adopt_inherited_socket_lock, INHERITED_SOCKET_LOCK_FD_ENV};
        use std::os::fd::AsRawFd as _;
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("driver.sock");
        let path = socket.to_str().unwrap();
        let held = claim_daemon_lock(&AppPaths::pipe_lock_for(path), path, Duration::ZERO).unwrap();
        let mut env = crate::env_vars::Overrides::new();

        // The same open file, as a relaunch inherits it.
        let inherited = unsafe { libc::dup(held.as_raw_fd()) };
        env.set(INHERITED_SOCKET_LOCK_FD_ENV, inherited.to_string());
        assert!(adopt_inherited_socket_lock(path).is_some());

        // Another open of the lock file, whose lock someone else holds.
        let foreign = std::fs::File::open(AppPaths::pipe_lock_for(path)).unwrap();
        let foreign_fd = unsafe { libc::dup(foreign.as_raw_fd()) };
        env.set(INHERITED_SOCKET_LOCK_FD_ENV, foreign_fd.to_string());
        assert!(adopt_inherited_socket_lock(path).is_none());

        // A descriptor for some other file.
        let other = tempfile::tempfile().unwrap();
        env.set(INHERITED_SOCKET_LOCK_FD_ENV, other.as_raw_fd().to_string());
        assert!(adopt_inherited_socket_lock(path).is_none());
        drop(held);
    }

    /// Run `stop` against a launch that claims the socket after `claim_after`
    /// and starts serving 300 ms after `stop` began. `stop` must wait for it,
    /// stop it, and leave nothing behind.
    async fn stop_a_launch(tag: &str, claim_after: Duration) {
        let _guard = crate::test_runtime_lock().lock().await;
        let (_driver, sdk, _calls) = crate::probe_sdk().await;
        let socket = unique_socket(tag);
        let stop = tokio::task::spawn_blocking({
            let socket = socket.clone();
            move || stop_daemon(&socket, Duration::from_secs(10), super::STOP_ABSENT_SETTLE)
        });
        tokio::time::sleep(claim_after).await;
        let lock = claim_socket(&socket).unwrap();
        assert!(matches!(
            presence(&socket).await,
            DaemonPresence::Starting { .. }
        ));
        tokio::time::sleep(Duration::from_millis(300).saturating_sub(claim_after)).await;
        assert!(!stop.is_finished(), "stop gave up on a starting daemon");
        let server = tokio::spawn({
            let socket = socket.clone();
            async move { serve_claimed_socket(sdk, &socket, None, lock, std::future::pending()).await }
        });

        assert_eq!(stop.await.unwrap().unwrap(), StopOutcome::Stopped);
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("the daemon exits after stop")
            .unwrap()
            .unwrap();
        assert_eq!(presence(&socket).await, DaemonPresence::Absent);
        let _ = std::fs::remove_file(AppPaths::pipe_lock_for(&socket));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_waits_for_a_starting_daemon_and_stops_it() {
        stop_a_launch("starting", Duration::ZERO).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_sees_a_launch_that_claims_the_socket_just_after_it_starts() {
        stop_a_launch("claiming", Duration::from_millis(150)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn presence_reports_a_permissions_pending_gate() {
        let _guard = crate::test_runtime_lock().lock().await;
        let (driver, sdk, _calls) = crate::probe_sdk().await;
        let socket = unique_socket("gate");
        driver.set_awaiting_permissions(true);
        let server = tokio::spawn({
            let socket = socket.clone();
            async move { run_serve(sdk, &socket, None).await }
        });

        assert_eq!(
            wait_until_serving(&socket).await,
            DaemonPresence::Serving {
                pid: std::process::id(),
                gate: ToolGate::PermissionsPending,
            }
        );
        driver.set_awaiting_permissions(false);
        assert_eq!(
            presence(&socket).await,
            DaemonPresence::Serving {
                pid: std::process::id(),
                gate: ToolGate::Open,
            }
        );

        let shutdown = DaemonRequest {
            method: "shutdown".into(),
            name: None,
            args: None,
            session_id: None,
            observation_origin: None,
            client_kind: None,
        };
        let socket_for_shutdown = socket.clone();
        tokio::task::spawn_blocking(move || send_request(&socket_for_shutdown, &shutdown))
            .await
            .unwrap()
            .unwrap();
        server.await.unwrap().unwrap();
        let _ = std::fs::remove_file(AppPaths::pipe_lock_for(&socket));
    }
}

#[cfg(all(test, unix))]
mod gate_tests {
    //! Ended-session resurrection guard wired into the `call` dispatch.
    //!
    //! Closes PR #1779's gap: `is_session_ended()` was dead code, so an
    //! in-flight per-call request landing AFTER `session_end` fired would
    //! re-create session-owned metadata (cursor registry / config override)
    //! the reaper already passed. The gate REJECTS a `call` carrying an ended
    //! session id LOUDLY (isError) — a silent benign-ok was a trap that looked
    //! like success while doing nothing. The session-lifecycle tools are exempt:
    //! a `start_session` re-declare REVIVES the id so its subsequent actions run
    //! again. Live and anonymous calls always pass through.

    use super::{run_serve, send_request, DaemonRequest};
    use async_trait::async_trait;
    use cua_driver_core::protocol::ToolResult;
    use cua_driver_core::tool::{Tool, ToolDef, ToolRegistry};
    use serde_json::Value;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static PROBE_INVOCATIONS: AtomicUsize = AtomicUsize::new(0);

    struct ProbeTool {
        def: ToolDef,
    }

    impl ProbeTool {
        fn new() -> Self {
            Self {
                def: ToolDef {
                    name: "probe".into(),
                    description: "test probe; bumps a shared invocation counter".into(),
                    input_schema: serde_json::json!({"type": "object"}),
                    read_only: false,
                    destructive: false,
                    idempotent: true,
                    open_world: false,
                },
            }
        }
    }

    fn register_probe(registry: &mut ToolRegistry) {
        registry.register(Box::new(ProbeTool::new()));
    }

    #[async_trait]
    impl Tool for ProbeTool {
        fn def(&self) -> &ToolDef {
            &self.def
        }
        async fn invoke(&self, _args: Value) -> ToolResult {
            PROBE_INVOCATIONS.fetch_add(1, Ordering::SeqCst);
            ToolResult::text("probe ran")
        }
    }

    /// The `(code, message)` of a `session_ended`-style refusal: a daemon
    /// `ok` envelope carrying the tool result the in-process runtime returns.
    fn ended_refusal(resp: &cua_driver_core::daemon::DaemonResponse) -> Option<(&str, &str)> {
        let result = resp.result.as_ref().filter(|_| resp.ok)?;
        if result.get("isError") != Some(&Value::Bool(true)) {
            return None;
        }
        let refusal = result.pointer("/structuredContent/refusal")?;
        Some((
            refusal.get("code")?.as_str()?,
            refusal.get("message")?.as_str()?,
        ))
    }

    fn call_req(sid: Option<&str>) -> DaemonRequest {
        DaemonRequest {
            method: "call".into(),
            name: Some("probe".into()),
            args: Some(serde_json::json!({})),
            session_id: sid.map(|s| s.to_owned()),
            observation_origin: None,
            client_kind: None,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ended_session_and_runtime_revocation_are_gated() {
        let _runtime_guard = crate::test_runtime_lock().lock().await;
        PROBE_INVOCATIONS.store(0, Ordering::SeqCst);

        let driver =
            cua_driver_sdk::CuaDriver::create_for_host(cua_driver_sdk::DriverHostOptions {
                cursor: cursor_overlay::CursorConfig {
                    enabled: false,
                    ..cursor_overlay::CursorConfig::default()
                },
                host_owns_permission_ux: false,
                host_bundle_id: None,
                claude_code_compatibility: false,
                prepare_desktop_environment: false,
                register_host_tools: Some(register_probe),
                authorization_host: None,
                activity_observer: None,
            });
        let direct_driver = driver.clone();
        let sdk = crate::sdk_adapter::SdkAdapter::load(driver)
            .await
            .expect("SDK adapter");
        let direct = direct_driver
            .call_tool("probe".into(), "{}".into())
            .await
            .expect("direct SDK probe");
        assert!(direct.raw_json.contains("probe ran"));
        assert_eq!(PROBE_INVOCATIONS.load(Ordering::SeqCst), 1);
        PROBE_INVOCATIONS.store(0, Ordering::SeqCst);

        // Unique temp socket — never the default socket / CuaDriver.app daemon.
        let socket = format!(
            "/tmp/cua-driver-gate-test-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let socket_for_server = socket.clone();
        let reg_for_server = sdk.clone();
        let server = tokio::spawn(async move {
            let _ = run_serve(reg_for_server, &socket_for_server, None).await;
        });

        // Wait for the daemon to bind.
        for _ in 0..100 {
            if std::path::Path::new(&socket).exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        let sid = "gate-test-session-A1B2C3";

        let unknown_socket = socket.clone();
        let unknown = DaemonRequest {
            method: "call".into(),
            name: Some("get_active_window".into()),
            args: Some(serde_json::json!({})),
            session_id: Some(sid.to_owned()),
            observation_origin: None,
            client_kind: None,
        };
        let response = tokio::task::spawn_blocking(move || send_request(&unknown_socket, &unknown))
            .await
            .unwrap()
            .expect("unknown call response");
        assert!(!response.ok);
        assert_eq!(response.exit_code, Some(64));
        assert_eq!(
            response.error.as_deref(),
            Some("Unknown tool: get_active_window")
        );

        // 1. LIVE session call → tool runs.
        let socket1 = socket.clone();
        let s1 = sid.to_owned();
        let resp =
            tokio::task::spawn_blocking(move || send_request(&socket1, &call_req(Some(&s1))))
                .await
                .unwrap()
                .expect("live call response");
        assert!(resp.ok, "live-session call should succeed");
        assert_eq!(
            PROBE_INVOCATIONS.load(Ordering::SeqCst),
            1,
            "live-session call must invoke the tool"
        );

        // 2. End the session (mirrors the control-conn EOF reaper path).
        let socket2 = socket.clone();
        let end = DaemonRequest {
            method: "session_end".into(),
            name: None,
            args: None,
            session_id: Some(sid.to_owned()),
            observation_origin: None,
            client_kind: None,
        };
        let resp = tokio::task::spawn_blocking(move || send_request(&socket2, &end))
            .await
            .unwrap()
            .expect("session_end response");
        assert!(resp.ok, "session_end should ack ok");

        // 3. ENDED session call carrying the same sid → REJECTED LOUDLY. The
        //    tool must NOT run, and the caller must see a failure (not a phantom
        //    success that silently does nothing).
        let socket3 = socket.clone();
        let s3 = sid.to_owned();
        let resp =
            tokio::task::spawn_blocking(move || send_request(&socket3, &call_req(Some(&s3))))
                .await
                .unwrap()
                .expect("ended call response");
        assert_eq!(
            ended_refusal(&resp),
            Some((
                "session_ended",
                "this transport's unnamed session has ended; call start_session without a session label to start a new one",
            )),
            "ended-session call must be refused with the session_ended code; got {resp:?}"
        );
        assert_eq!(
            PROBE_INVOCATIONS.load(Ordering::SeqCst),
            1,
            "rejected ended-session call must not invoke the tool — resurrection closed"
        );

        // 3b. Explicit re-declare via start_session REVIVES the id.
        let socket3b = socket.clone();
        let s3b = sid.to_owned();
        let start = DaemonRequest {
            method: "call".into(),
            name: Some("start_session".into()),
            // The public lifecycle label is caller-declared. The transport
            // session id is cleanup metadata and cannot grant authority.
            args: Some(serde_json::json!({ "session": s3b.clone() })),
            session_id: Some(s3b),
            observation_origin: None,
            client_kind: None,
        };
        let resp = tokio::task::spawn_blocking(move || send_request(&socket3b, &start))
            .await
            .unwrap()
            .expect("start_session response");
        assert!(
            resp.ok,
            "start_session must run even for an ended id (lifecycle-exempt)"
        );

        // 3c. A call on the revived id now RUNS again.
        let socket3c = socket.clone();
        let s3c = sid.to_owned();
        let resp =
            tokio::task::spawn_blocking(move || send_request(&socket3c, &call_req(Some(&s3c))))
                .await
                .unwrap()
                .expect("revived call response");
        assert!(resp.ok, "call on a revived session should succeed");
        assert_eq!(
            PROBE_INVOCATIONS.load(Ordering::SeqCst),
            2,
            "revived-session call must invoke the tool again"
        );

        // 3d. Bulk revocation must update the adapter-local public tombstone
        // mirror as well as the runtime-private core tracker.
        let socket3d = socket.clone();
        let revoke_all = DaemonRequest {
            method: "revoke_authorization".into(),
            name: None,
            args: Some(serde_json::json!({"all": true})),
            session_id: None,
            observation_origin: None,
            client_kind: None,
        };
        let resp = tokio::task::spawn_blocking(move || send_request(&socket3d, &revoke_all))
            .await
            .unwrap()
            .expect("revoke-all response");
        assert!(resp.ok, "revoke-all should ack ok");

        let socket3e = socket.clone();
        let s3e = sid.to_owned();
        let resp =
            tokio::task::spawn_blocking(move || send_request(&socket3e, &call_req(Some(&s3e))))
                .await
                .unwrap()
                .expect("bulk-revoked call response");
        assert_eq!(
            ended_refusal(&resp).map(|(code, _)| code),
            Some("session_ended"),
            "bulk-revoked session call must be refused as ended; got {resp:?}"
        );
        assert_eq!(
            PROBE_INVOCATIONS.load(Ordering::SeqCst),
            2,
            "bulk-revoked session call must not invoke the tool"
        );

        // 4. Runtime-wide revocation is terminal for every later dispatch,
        // including anonymous calls that do not carry a public session label.
        let socket4 = socket.clone();
        let resp = tokio::task::spawn_blocking(move || send_request(&socket4, &call_req(None)))
            .await
            .unwrap()
            .expect("anon call response");
        assert!(
            resp.ok,
            "tool-level authorization refusals remain successful daemon envelopes"
        );
        let result = resp.result.expect("anonymous refusal result");
        assert_eq!(result.get("isError"), Some(&serde_json::Value::Bool(true)));
        assert_eq!(
            result.pointer("/structuredContent/refusal/code"),
            Some(&serde_json::Value::String(
                "authorization_suspended".to_owned()
            )),
            "anonymous calls must not bypass a terminal runtime revocation"
        );
        assert_eq!(
            PROBE_INVOCATIONS.load(Ordering::SeqCst),
            2,
            "runtime-wide revocation must stop anonymous dispatch"
        );

        // Tear down the daemon.
        let socket5 = socket.clone();
        let shutdown = DaemonRequest {
            method: "shutdown".into(),
            name: None,
            args: None,
            session_id: None,
            observation_origin: None,
            client_kind: None,
        };
        let _ = tokio::task::spawn_blocking(move || send_request(&socket5, &shutdown)).await;
        let _ = server.await;
        let _ = std::fs::remove_file(&socket);
    }

    /// Each `cua-driver mcp` process is its own transport. A label its
    /// sessions used must not stay poisoned for the next process once that
    /// one has closed, while a live owner keeps its labels and its explicit
    /// ends, and a label it ended explicitly still needs `start_session`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_closed_transports_session_labels_are_reusable() {
        let _runtime_guard = crate::test_runtime_lock().lock().await;
        PROBE_INVOCATIONS.store(0, Ordering::SeqCst);

        let driver =
            cua_driver_sdk::CuaDriver::create_for_host(cua_driver_sdk::DriverHostOptions {
                cursor: cursor_overlay::CursorConfig {
                    enabled: false,
                    ..cursor_overlay::CursorConfig::default()
                },
                host_owns_permission_ux: false,
                host_bundle_id: None,
                claude_code_compatibility: false,
                prepare_desktop_environment: false,
                register_host_tools: Some(register_probe),
                authorization_host: None,
                activity_observer: None,
            });
        let sdk = crate::sdk_adapter::SdkAdapter::load(driver)
            .await
            .expect("SDK adapter");
        let socket = format!(
            "/tmp/cua-driver-label-test-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let socket_for_server = socket.clone();
        let server = tokio::spawn(async move {
            let _ = run_serve(sdk, &socket_for_server, None).await;
        });
        for _ in 0..100 {
            if std::path::Path::new(&socket).exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        let send = |method: &str, name: Option<&str>, label: Option<&str>, transport: &str| {
            let socket = socket.clone();
            let request = DaemonRequest {
                method: method.into(),
                name: name.map(str::to_owned),
                args: label.map(|label| serde_json::json!({ "session": label })),
                session_id: Some(transport.to_owned()),
                observation_origin: None,
                client_kind: None,
            };
            async move {
                tokio::task::spawn_blocking(move || send_request(&socket, &request))
                    .await
                    .unwrap()
                    .expect("daemon response")
            }
        };
        let ran = |resp: &cua_driver_core::daemon::DaemonResponse| {
            resp.ok
                && resp
                    .result
                    .as_ref()
                    .and_then(|result| result.get("isError"))
                    != Some(&serde_json::Value::Bool(true))
        };
        let (a, b, c) = (
            "label-test-transport-a",
            "label-test-transport-b",
            "label-test-transport-c",
        );

        // Transport A uses two labels and explicitly ends one of them.
        assert!(ran(&send("call", Some("probe"), Some("calc"), a).await));
        assert!(ran(&send("call", Some("probe"), Some("done"), a).await));
        assert!(ran(
            &send("call", Some("end_session"), Some("done"), a).await
        ));
        let ended = send("call", Some("probe"), Some("done"), a).await;
        assert_eq!(
            ended_refusal(&ended).map(|(code, _)| code),
            Some("session_ended"),
            "an explicit end stays terminal for its live owner: {ended:?}"
        );

        // A's process exits: its control connection ends its transport.
        assert!(send("session_end", None, None, a).await.ok);
        let late = send("call", Some("probe"), Some("calc"), a).await;
        assert!(
            !ran(&late),
            "a late call from the closed transport stays refused"
        );
        assert_eq!(PROBE_INVOCATIONS.load(Ordering::SeqCst), 2);

        // The next transport reuses the label A never ended.
        assert!(ran(&send("call", Some("probe"), Some("calc"), b).await));
        assert_eq!(PROBE_INVOCATIONS.load(Ordering::SeqCst), 3);

        // The label A ended explicitly stays refused for ordinary calls after
        // A closed, and any other transport may restart it with start_session.
        let still_ended = send("call", Some("probe"), Some("done"), b).await;
        assert_eq!(
            ended_refusal(&still_ended),
            Some((
                "session_ended",
                "session 'done' has ended; call start_session with session 'done' to start it again, or use a new session label",
            )),
            "{still_ended:?}"
        );
        assert!(ran(
            &send("call", Some("start_session"), Some("done"), b).await
        ));
        assert!(ran(&send("call", Some("probe"), Some("done"), b).await));
        assert_eq!(PROBE_INVOCATIONS.load(Ordering::SeqCst), 4);

        // A label held by a live transport is not available to another one.
        let foreign = send("call", Some("probe"), Some("calc"), c).await;
        assert!(!ran(&foreign), "{:?}", foreign.result);
        let foreign_start = send("call", Some("start_session"), Some("calc"), c).await;
        assert!(!ran(&foreign_start), "{:?}", foreign_start.result);
        assert_eq!(PROBE_INVOCATIONS.load(Ordering::SeqCst), 4);

        let _ = send("shutdown", None, None, a).await;
        let _ = server.await;
        let _ = std::fs::remove_file(&socket);
    }

    /// A label a live `cua-driver mcp` process started is refused to a
    /// `cua-driver call` as held by another connection, not as ended, and
    /// runs for the CLI once the MCP process has closed (#4724).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_live_label_held_by_another_transport_is_refused_as_owned_not_ended() {
        let _runtime_guard = crate::test_runtime_lock().lock().await;
        PROBE_INVOCATIONS.store(0, Ordering::SeqCst);

        let driver =
            cua_driver_sdk::CuaDriver::create_for_host(cua_driver_sdk::DriverHostOptions {
                cursor: cursor_overlay::CursorConfig {
                    enabled: false,
                    ..cursor_overlay::CursorConfig::default()
                },
                host_owns_permission_ux: false,
                host_bundle_id: None,
                claude_code_compatibility: false,
                prepare_desktop_environment: false,
                register_host_tools: Some(register_probe),
                authorization_host: None,
                activity_observer: None,
            });
        let sdk = crate::sdk_adapter::SdkAdapter::load(driver)
            .await
            .expect("SDK adapter");
        let socket = format!(
            "/tmp/cua-driver-owned-test-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let socket_for_server = socket.clone();
        let server = tokio::spawn(async move {
            let _ = run_serve(sdk, &socket_for_server, None).await;
        });
        for _ in 0..100 {
            if std::path::Path::new(&socket).exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        let send = |method: &str, name: Option<&str>, label: Option<&str>, transport: &str| {
            let socket = socket.clone();
            let request = DaemonRequest {
                method: method.into(),
                name: name.map(str::to_owned),
                args: label.map(|label| serde_json::json!({ "session": label })),
                session_id: Some(transport.to_owned()),
                observation_origin: None,
                client_kind: None,
            };
            async move {
                tokio::task::spawn_blocking(move || send_request(&socket, &request))
                    .await
                    .unwrap()
                    .expect("daemon response")
            }
        };
        let refusal = |resp: &cua_driver_core::daemon::DaemonResponse| {
            assert!(resp.ok, "{resp:?}");
            let result = resp.result.clone().expect("tool result");
            assert_eq!(result.get("isError"), Some(&Value::Bool(true)), "{result}");
            result
                .pointer("/structuredContent/refusal")
                .cloned()
                .unwrap_or_else(|| panic!("no refusal in {result}"))
        };
        // The transport ids `cua-driver mcp` and `cua-driver call` send.
        let (mcp, cli) = ("mcp-owned-test-4724", "cli-owned-test-4724");

        let started = send("call", Some("start_session"), Some("ra-transport"), mcp).await;
        assert!(started.ok, "{started:?}");
        assert!(
            send("call", Some("probe"), Some("ra-transport"), mcp)
                .await
                .ok
        );
        assert_eq!(PROBE_INVOCATIONS.load(Ordering::SeqCst), 1);

        let foreign = refusal(&send("call", Some("probe"), Some("ra-transport"), cli).await);
        assert_eq!(
            foreign,
            serde_json::json!({
                "code": "session_owned_by_other_transport",
                "message": "session 'ra-transport' is live on another connection (mcp_stdio); make this call from that connection, or use a new session label here",
                "owner_transport": "mcp_stdio",
            })
        );
        let foreign_start = send("call", Some("start_session"), Some("ra-transport"), cli).await;
        assert_eq!(refusal(&foreign_start), foreign);
        let result = foreign_start.result.as_ref().unwrap();
        let hint = result
            .pointer("/structuredContent/hint")
            .and_then(Value::as_str)
            .unwrap();
        assert!(hint.contains("Make the call from that connection, or use a new session label."));
        assert!(result.pointer("/structuredContent/next_call").is_none());
        assert!(result["content"].as_array().unwrap().iter().any(|item| {
            item["text"]
                .as_str()
                .is_some_and(|text| text.contains(hint))
        }));
        let serialized = result.to_string();
        assert!(!serialized.contains(mcp));
        assert!(!serialized.contains(cli));
        assert!(!serialized.contains("__cua_runtime_"));

        assert_eq!(
            PROBE_INVOCATIONS.load(Ordering::SeqCst),
            1,
            "the refused call must not run the tool"
        );

        // Once the MCP process closes, the CLI's next call starts the label.
        assert!(send("session_end", None, None, mcp).await.ok);
        let after = send("call", Some("probe"), Some("ra-transport"), cli).await;
        assert!(after.ok, "{after:?}");
        assert_ne!(
            after
                .result
                .as_ref()
                .and_then(|result| result.get("isError")),
            Some(&Value::Bool(true)),
            "{after:?}"
        );
        assert_eq!(PROBE_INVOCATIONS.load(Ordering::SeqCst), 2);
        // The closed MCP transport binds no label again, so a second MCP
        // connection checks the reverse direction.
        let reverse = send(
            "call",
            Some("start_session"),
            Some("ra-transport"),
            "mcp-owned-test-4724-second",
        )
        .await;
        assert_eq!(refusal(&reverse)["owner_transport"], "cli");
        assert_eq!(
            refusal(&reverse)["code"],
            "session_owned_by_other_transport"
        );
        let repeated = send("call", Some("start_session"), Some("ra-transport"), cli).await;
        assert_ne!(repeated.result.unwrap()["isError"], true);

        let _ = send("shutdown", None, None, cli).await;
        let _ = server.await;
        let _ = std::fs::remove_file(&socket);
    }
}

#[cfg(test)]
mod permission_gate_tests {
    use super::bind_trusted_connection;
    use std::sync::atomic::Ordering;

    fn refusal_code(result: &serde_json::Value) -> Option<&str> {
        result.pointer("/structuredContent/refusal/code")?.as_str()
    }

    /// On main the socket checked the gate before anything else, so a pending
    /// gate answers `permissions_pending` even for an unknown tool, an ended
    /// session or a call authorization would refuse. Each of those keeps its
    /// own answer once the gate opens.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn socket_permissions_pending_wins_over_every_other_refusal() {
        use super::{run_serve, send_request, DaemonRequest, ToolObservationOrigin};
        let _guard = crate::test_runtime_lock().lock().await;
        let (driver, sdk, calls) = crate::probe_sdk().await;
        let socket = format!(
            "/tmp/cua-driver-pending-{}-{}.sock",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        );
        let server = tokio::spawn({
            let (sdk, socket) = (sdk.clone(), socket.clone());
            async move {
                let _ = run_serve(sdk, &socket, None).await;
            }
        });
        for _ in 0..100 {
            if std::path::Path::new(&socket).exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let send = |request: DaemonRequest| {
            let socket = socket.clone();
            async move {
                tokio::task::spawn_blocking(move || send_request(&socket, &request))
                    .await
                    .unwrap()
                    .expect("daemon response")
            }
        };
        let request =
            |method: &str, name: Option<&str>, args, session: Option<&str>| DaemonRequest {
                method: method.into(),
                name: name.map(str::to_owned),
                args,
                session_id: session.map(str::to_owned),
                observation_origin: None,
                client_kind: None,
            };
        let ended = "pending-ended-session";
        let probe = |session| {
            request(
                "call",
                Some("get_screen_size"),
                Some(serde_json::json!({})),
                session,
            )
        };
        let refusals = || {
            [
                (
                    "unknown tool",
                    request(
                        "call",
                        Some("no_such_tool"),
                        Some(serde_json::json!({})),
                        None,
                    ),
                ),
                ("ended session", probe(Some(ended))),
                (
                    "failed authorization",
                    request(
                        "call",
                        Some("click"),
                        Some(serde_json::json!({"pid": std::process::id(), "x": 1, "y": 1})),
                        None,
                    ),
                ),
            ]
        };

        assert!(send(probe(Some(ended))).await.ok);
        assert!(
            send(request("session_end", None, None, Some(ended)))
                .await
                .ok
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        driver.set_awaiting_permissions(true);
        let mut proxied = probe(None);
        proxied.observation_origin = Some(ToolObservationOrigin::McpProxy);
        let proxied = send(proxied).await;
        assert!(
            proxied.ok,
            "the MCP proxy forwards the refusal as a tool result"
        );
        assert_eq!(
            proxied.result.as_ref().and_then(refusal_code),
            Some("permissions_pending")
        );
        for (label, call) in std::iter::once(("open call", probe(None))).chain(refusals()) {
            let pending = send(call).await;
            assert!(!pending.ok, "{label}");
            assert_eq!(pending.exit_code, Some(75), "{label}: {:?}", pending.error);
            assert!(
                pending
                    .error
                    .as_deref()
                    .is_some_and(|message| message.starts_with("permissions_pending:")),
                "{label}: {:?}",
                pending.error
            );
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "no tool may run while pending"
        );

        driver.set_awaiting_permissions(false);
        let [unknown, ended_session, failed_authorization] = refusals();
        let ended_refused = send(ended_session.1).await;
        assert!(ended_refused.ok, "{:?}", ended_refused.error);
        assert_eq!(
            ended_refused.result.as_ref().and_then(refusal_code),
            Some("session_ended")
        );
        for ((label, call), (code, text)) in [unknown, failed_authorization].into_iter().zip([
            (64, "Unknown tool: no_such_tool"),
            (1, "own authorization process"),
        ]) {
            let refused = send(call).await;
            assert_eq!(
                refused.exit_code,
                Some(code),
                "{label}: {:?}",
                refused.error
            );
            assert!(
                refused
                    .error
                    .as_deref()
                    .is_some_and(|message| message.contains(text)),
                "{label}: {:?}",
                refused.error
            );
        }
        let open = send(probe(None)).await;
        assert!(open.ok, "{:?}", open.error);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        let _ = send(request("shutdown", None, None, None)).await;
        let _ = server.await;
        let _ = std::fs::remove_file(&socket);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_late_grant_reopens_tool_calls_without_a_restart() {
        let _guard = crate::test_runtime_lock().lock().await;
        let (driver, _sdk, calls) = crate::probe_sdk().await;
        let call = || driver.call_tool("get_screen_size".into(), "{}".into());
        let refused = |result: cua_driver_sdk::ToolResult| {
            let value: serde_json::Value = serde_json::from_str(&result.raw_json).unwrap();
            refusal_code(&value) == Some("permissions_pending")
        };

        driver.set_awaiting_permissions(true);
        assert!(super::settle_permission_gate(driver.clone(), true, || unreachable!()).is_none());
        assert!(!refused(call().await.unwrap()));

        driver.set_awaiting_permissions(true);
        super::settle_permission_gate(driver.clone(), false, || anyhow::bail!("not granted"))
            .expect("a timed-out gate keeps polling")
            .join()
            .unwrap();
        assert!(refused(call().await.unwrap()));

        super::settle_permission_gate(driver.clone(), false, || Ok(()))
            .expect("a timed-out gate keeps polling")
            .join()
            .unwrap();
        assert!(!refused(call().await.unwrap()));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        driver.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn trusted_session_call_waits_for_the_permission_gate() {
        let _guard = crate::test_runtime_lock().lock().await;
        let (driver, sdk, calls) = crate::probe_sdk().await;
        let options = cua_driver_sdk::TrustedSessionOptions {
            public_session: "pending-trusted".into(),
            mode: cua_driver_sdk::SessionPermissionMode::Standard,
            ttl_seconds: 60,
            idle_ttl_seconds: 30,
            capability_manifest_path: None,
            bounded_manifest_path: None,
        };
        // The `trusted_session_call` arm calls this bound session directly.
        let connection = bind_trusted_connection(&sdk, options, "trusted-pending".into())
            .expect("bind trusted session");
        let call = || {
            connection
                .session
                .call_tool("get_screen_size".into(), "{}".into())
        };

        driver.set_awaiting_permissions(true);
        let pending: serde_json::Value =
            serde_json::from_str(&call().await.expect("refusal result").raw_json).unwrap();
        assert_eq!(refusal_code(&pending), Some("permissions_pending"));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "no tool may run while pending"
        );

        driver.set_awaiting_permissions(false);
        assert!(!call().await.expect("tool result").is_error);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        connection.session.close();
        sdk.shutdown().await.unwrap();
    }

    /// The `trusted_session_call` socket arm binds only for an embedded peer
    /// whose process is the daemon's parent, so the daemon runs in a child
    /// copy of this test binary and this process is that host. The child
    /// starts with the gate pending and opens it when stdin says `open`.
    #[cfg(unix)]
    #[test]
    fn socket_trusted_session_call_waits_for_the_permission_gate() {
        use std::io::{BufRead as _, BufReader, Write as _};
        const CHILD_SOCKET_ENV: &str = "CUA_DRIVER_TRUSTED_GATE_TEST_SOCKET";

        if let Some(socket) = std::env::var_os(CHILD_SOCKET_ENV) {
            let socket = socket.into_string().expect("UTF-8 socket path");
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async {
                let (driver, sdk, calls) = crate::probe_sdk().await;
                driver.set_awaiting_permissions(true);
                let opener = driver.clone();
                std::thread::spawn(move || {
                    for line in std::io::stdin().lock().lines() {
                        if line.as_deref().is_ok_and(|line| line == "open") {
                            opener.set_awaiting_permissions(false);
                        }
                    }
                });
                super::run_serve(sdk.clone(), &socket, None)
                    .await
                    .expect("serve");
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    1,
                    "only the call after the gate opened may run"
                );
                sdk.shutdown().await.unwrap();
            });
            return;
        }

        let directory = tempfile::Builder::new()
            .prefix("cua-tg-")
            .tempdir_in("/tmp")
            .expect("socket directory");
        let socket = directory.path().join("d.sock");
        struct Reaped(std::process::Child);
        impl Drop for Reaped {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut child = Reaped(
            std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "serve::permission_gate_tests::socket_trusted_session_call_waits_for_the_permission_gate",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_SOCKET_ENV, &socket)
            .env(cua_driver_core::EMBEDDED_ENV, "1")
            .env_remove(cua_driver_core::PARENT_LIVENESS_STDIN_ENV)
            .env_remove("CUA_DRIVER_RS_MCP_HTTP_PORT")
            .env_remove("CUA_DRIVER_ENVELOPE_HTTP_PORT")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("spawn embedded daemon"),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !socket.exists() {
            assert!(
                std::time::Instant::now() < deadline && child.0.try_wait().unwrap().is_none(),
                "embedded daemon never bound {}",
                socket.display()
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        let stream = std::os::unix::net::UnixStream::connect(&socket).expect("connect");
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        let mut replies = BufReader::new(stream.try_clone().unwrap());
        let mut send = |method: &str, name: Option<&str>, args: Option<serde_json::Value>| {
            let request = super::DaemonRequest {
                method: method.into(),
                name: name.map(str::to_owned),
                args,
                session_id: None,
                observation_origin: None,
                client_kind: None,
            };
            let mut line = serde_json::to_string(&request).unwrap();
            line.push('\n');
            (&stream).write_all(line.as_bytes()).unwrap();
            let mut reply = String::new();
            replies.read_line(&mut reply).expect("daemon reply");
            serde_json::from_str::<super::DaemonResponse>(&reply).expect("daemon response")
        };
        let tool_result = |reply: super::DaemonResponse| {
            assert!(reply.ok, "{:?}", reply.error);
            reply.result.expect("tool result")
        };
        let probe = || Some(serde_json::json!({}));

        let bound = send(
            "trusted_session_begin",
            None,
            Some(
                serde_json::to_value(cua_driver_sdk::TrustedSessionOptions {
                    public_session: "pending-trusted-socket".into(),
                    mode: cua_driver_sdk::SessionPermissionMode::Standard,
                    ttl_seconds: 60,
                    idle_ttl_seconds: 30,
                    capability_manifest_path: None,
                    bounded_manifest_path: None,
                })
                .unwrap(),
            ),
        );
        assert!(bound.ok, "parent peer must bind: {:?}", bound.error);

        let pending = tool_result(send(
            "trusted_session_call",
            Some("get_screen_size"),
            probe(),
        ));
        assert_eq!(refusal_code(&pending), Some("permissions_pending"));

        let mut stdin = child.0.stdin.take().unwrap();
        writeln!(stdin, "open").unwrap();
        // A refused call never reaches the tool, so polling keeps the
        // child's exactly-once count meaningful.
        let opened = loop {
            let result = tool_result(send(
                "trusted_session_call",
                Some("get_screen_size"),
                probe(),
            ));
            if refusal_code(&result) != Some("permissions_pending") {
                break result;
            }
            assert!(std::time::Instant::now() < deadline, "gate never opened");
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert_eq!(refusal_code(&opened), None, "{opened}");
        assert_eq!(opened["content"][0]["text"], "probe ran");

        drop(replies);
        drop(stream);
        let socket = socket.to_str().unwrap().to_owned();
        let _ = super::send_request(
            &socket,
            &super::DaemonRequest {
                method: "shutdown".into(),
                name: None,
                args: None,
                session_id: None,
                observation_origin: None,
                client_kind: None,
            },
        );
        drop(stdin);
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "embedded daemon did not exit after shutdown"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert!(status.success(), "embedded daemon child failed: {status}");
    }
}

#[cfg(test)]
mod telemetry_routing_tests {
    use super::*;

    fn request(origin: Option<ToolObservationOrigin>) -> DaemonRequest {
        DaemonRequest {
            method: "call".into(),
            name: Some("browser_click".into()),
            args: Some(serde_json::json!({})),
            session_id: Some("bounded-session".into()),
            observation_origin: origin,
            client_kind: None,
        }
    }

    #[test]
    fn observation_origin_is_additive_and_backward_compatible() {
        let legacy: DaemonRequest = serde_json::from_value(serde_json::json!({
            "method": "call",
            "name": "click",
            "args": {},
            "session_id": "bounded-session"
        }))
        .unwrap();
        assert_eq!(legacy.observation_origin, None);

        let current = serde_json::to_value(request(Some(ToolObservationOrigin::McpProxy))).unwrap();
        assert_eq!(current["observation_origin"], "mcp_proxy");
    }
}

#[cfg(test)]
mod trusted_resume_tests {
    use super::{take_trusted_resume_record, TrustedResumeRecord, TrustedResumeRegistry};
    use cua_driver_sdk::{SessionPermissionMode, TrustedSessionOptions};
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio::sync::Mutex;

    fn record(expires_at: Instant, transport_session: &str) -> TrustedResumeRecord {
        TrustedResumeRecord {
            options: TrustedSessionOptions {
                public_session: "public-test".into(),
                mode: SessionPermissionMode::Standard,
                ttl_seconds: 60,
                idle_ttl_seconds: 30,
                capability_manifest_path: None,
                bounded_manifest_path: None,
            },
            transport_session: transport_session.into(),
            expires_at,
        }
    }

    #[tokio::test]
    async fn resume_credentials_are_single_use_expiring_and_prune_orphans() {
        let now = Instant::now();
        let registry: TrustedResumeRegistry = Arc::new(Mutex::new(HashMap::from([
            ("expired-target".into(), record(now, "expired-target-lease")),
            ("expired-orphan".into(), record(now, "expired-orphan-lease")),
            (
                "live".into(),
                record(now + Duration::from_secs(60), "live-lease"),
            ),
        ])));

        let error = take_trusted_resume_record(&registry, "expired-target")
            .await
            .expect_err("expired credential must fail closed");
        assert!(error.contains("expired"));
        assert!(!registry.lock().await.contains_key("expired-orphan"));

        let live = take_trusted_resume_record(&registry, "live")
            .await
            .expect("live credential is consumed once");
        assert_eq!(live.transport_session, "live-lease");
        let replay = take_trusted_resume_record(&registry, "live")
            .await
            .expect_err("consumed credential must not replay");
        assert!(replay.contains("unavailable or already used"));
    }
}

#[cfg(all(test, any(unix, target_os = "windows")))]
mod connection_reaping_tests {
    use super::reap_finished_connections;

    #[tokio::test]
    async fn finished_connection_tasks_are_released() {
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..8 {
            tasks.spawn(async {});
        }
        let live = tokio::sync::Notify::new();
        let live = std::sync::Arc::new(live);
        let waiter = live.clone();
        tasks.spawn(async move { waiter.notified().await });
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }

        reap_finished_connections(&mut tasks);

        assert_eq!(tasks.len(), 1, "only the still-running connection remains");
        live.notify_one();
    }

    #[tokio::test]
    async fn a_panicked_connection_task_is_reaped_without_panicking_the_daemon() {
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async { panic!("connection task panic") });
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        reap_finished_connections(&mut tasks);
        assert!(tasks.is_empty());
    }
}

#[cfg(test)]
mod service_authorization_status_tests {
    use super::service_authorization_status;

    #[test]
    fn only_an_embedded_authenticated_service_reports_binding_ready() {
        let standalone = service_authorization_status(false);
        assert_eq!(standalone["session_mode_delegation_ready"], false);

        let embedded = service_authorization_status(true);
        assert_eq!(embedded["session_mode_delegation_enabled"], true);
        assert_eq!(embedded["session_mode_delegation_ready"], true);
        assert_eq!(
            embedded["session_mode_delegation_blocker"],
            serde_json::Value::Null
        );
        assert_eq!(
            embedded["session_mode_binding"],
            "authenticated_embedded_host_connection"
        );
    }
}

#[cfg(test)]
mod session_boundary_tests {
    use super::{active_proxy_sessions, inject_browser_approvals};
    use cua_driver_core::browser::download::MCP_HOST_DOWNLOAD_APPROVAL_ARG;
    use serde_json::json;

    #[test]
    fn browser_download_approval_requires_a_live_proxy_session() {
        // Daemon shutdown tests clear the shared proxy-session set.
        let _guard = crate::test_runtime_lock().blocking_lock();
        let session = "approval-boundary-test";
        let mut raw_download = json!({"destination_root": "/private/path"});
        inject_browser_approvals("browser_download", &mut raw_download, Some(session));
        assert!(raw_download.get(MCP_HOST_DOWNLOAD_APPROVAL_ARG).is_none());

        active_proxy_sessions()
            .lock()
            .unwrap()
            .insert(session.to_owned());
        let mut proxy_download = json!({"destination_root": "/private/path"});
        inject_browser_approvals("browser_download", &mut proxy_download, Some(session));
        active_proxy_sessions().lock().unwrap().remove(session);
        assert_eq!(proxy_download[MCP_HOST_DOWNLOAD_APPROVAL_ARG], true);
    }
}

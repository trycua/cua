// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One accepted connection: read request lines, answer each, and release
//! whatever the connection owned when it ends.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cua_driver_core::ipc::lanes;
use cua_driver_core::ipc::policy_host::{self, Bridge};
use cua_driver_live::{SdkAdapter, Sessions};
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};
use tokio::sync::{oneshot, Mutex};

use super::listener::Client;
use super::{DaemonRequest, DaemonResponse};

/// State every connection of one daemon shares.
#[derive(Clone)]
pub(super) struct Service {
    sdk: Arc<SdkAdapter>,
    shutdown: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    resumable: TrustedResumeRegistry,
    /// The sessions of CLI commands, which outlive each command.
    sessions: Sessions,
    /// Where the embedding app attaches its policy hook.
    policy_host: Option<Arc<Bridge>>,
    #[cfg(target_os = "macos")]
    display_frame_root: Option<std::path::PathBuf>,
}

impl Service {
    /// The receiver resolves once a client asks the daemon to shut down.
    pub(super) fn new(
        sdk: Arc<SdkAdapter>,
        policy_host: Option<Arc<Bridge>>,
    ) -> (Self, oneshot::Receiver<()>) {
        let (shutdown, requested) = oneshot::channel();
        let service = Self {
            sdk,
            shutdown: Arc::new(Mutex::new(Some(shutdown))),
            resumable: TrustedResumeRegistry::default(),
            sessions: Sessions::default(),
            policy_host,
            #[cfg(target_os = "macos")]
            display_frame_root: None,
        };
        (service, requested)
    }

    /// Enable verified, pre-captured display-frame handoff beneath `root` for
    /// custom-socket macOS daemons.
    #[cfg(target_os = "macos")]
    pub(super) fn with_display_frame_root(mut self, root: Option<std::path::PathBuf>) -> Self {
        self.display_frame_root = root;
        self
    }

    /// End every session, then the runtime. Call once no connection is left.
    pub(super) async fn shutdown(self) -> Result<(), String> {
        self.sessions.stop_all().await;
        self.sdk.shutdown().await.map_err(|error| error.to_string())
    }

    /// Serve one authenticated client until it disconnects.
    pub(super) async fn serve(self, client: Client) {
        let mut connection = Connection {
            service: self,
            is_embedded_host: client.is_embedded_host,
            control_session: None,
            trusted: None,
        };
        connection.run(client.reader, client.writer).await;
        connection.release().await;
    }
}

struct Connection {
    service: Service,
    is_embedded_host: bool,
    /// Legacy `session_begin` binds cleanup to the control connection.
    control_session: Option<String>,
    trusted: Option<TrustedConnectionSession>,
}

async fn reply(writer: &mut lanes::ServerWriter, response: DaemonResponse) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt as _;
    let mut line = serde_json::to_vec(&response)?;
    line.push(b'\n');
    writer.write_all(&line).await?;
    Ok(())
}

fn respond(result: Result<Value, String>, error_code: i32) -> DaemonResponse {
    match result {
        Ok(value) => DaemonResponse::ok(value),
        Err(error) => DaemonResponse::err(error, error_code),
    }
}

fn empty_object() -> Value {
    Value::Object(serde_json::Map::new())
}

/// Read through any pipelined requests to see a disconnect. Keep even a
/// partial line for the normal decoder. At the read-ahead limit, apply
/// backpressure instead of treating a full buffer as EOF.
async fn disconnected(reader: &mut (impl AsyncBufRead + Unpin), ahead: &mut Vec<u8>) {
    while let Ok(bytes) = reader.fill_buf().await {
        if bytes.is_empty() {
            return;
        }
        let n = bytes.len().min(lanes::MAX_REPLY - ahead.len());
        if n == 0 {
            return std::future::pending().await;
        }
        ahead.extend_from_slice(&bytes[..n]);
        reader.consume(n);
    }
}

impl Connection {
    fn is_fresh(&self) -> bool {
        self.control_session.is_none() && self.trusted.is_none()
    }

    async fn run(
        &mut self,
        reader: impl tokio::io::AsyncRead + Unpin + Send + 'static,
        mut writer: lanes::ServerWriter,
    ) {
        let mut reader = tokio::io::BufReader::new(reader);
        let mut ahead = std::io::Cursor::new(Vec::new());
        loop {
            let mut lines = lanes::Lines::new((&mut ahead).chain(&mut reader), lanes::MAX_REPLY);
            let Ok(Some(line)) = lines.next().await else {
                return;
            };
            if ahead.position() == ahead.get_ref().len() as u64 {
                ahead = std::io::Cursor::default();
            }
            let request: DaemonRequest = match serde_json::from_slice(&line) {
                Ok(request) => request,
                Err(error) => {
                    let response = DaemonResponse::err(format!("JSON parse error: {error}"), 65);
                    if reply(&mut writer, response).await.is_err() {
                        return;
                    }
                    continue;
                }
            };
            let response = match request.method.as_str() {
                // The stream methods hand the whole connection to another
                // protocol, so they never return here.
                "session_begin" if request.args.is_some() => match self.lane_surface(request) {
                    Ok(surface) => {
                        let Service { sdk, sessions, .. } = &self.service;
                        let reader = ahead.chain(reader);
                        let _ =
                            cua_driver_live::accept(sdk.clone(), sessions, surface, reader, writer)
                                .await;
                        return;
                    }
                    Err(refusal) => refusal,
                },
                policy_host::METHOD => match self.policy_seat() {
                    Ok(seat) => {
                        let accepted = DaemonResponse::ok(json!({"policy_host": true}));
                        if reply(&mut writer, accepted).await.is_ok() {
                            if let Err(error) = seat.serve(ahead.chain(reader), writer).await {
                                tracing::warn!("policy host channel closed: {error}");
                            }
                        }
                        return;
                    }
                    Err(refusal) => refusal,
                },
                "shutdown" | "shutdown_if_pid" => match check_shutdown(&request) {
                    Ok(()) => {
                        let accepted = DaemonResponse::ok(json!({"shutdown": true}));
                        let _ = reply(&mut writer, accepted).await;
                        if let Some(shutdown) = self.service.shutdown.lock().await.take() {
                            let _ = shutdown.send(());
                        }
                        return;
                    }
                    Err(refusal) => refusal,
                },
                "call" | "trusted_session_call" => tokio::select! {
                    biased;
                    () = disconnected(&mut reader, ahead.get_mut()) => {
                        // Dropping answer also drops the request's focus loan.
                        #[cfg(target_os = "macos")]
                        platform_macos::key_focus_guard::KEY_FOCUS.end_detached();
                        return;
                    }
                    response = self.answer(request) => response,
                },
                _ => self.answer(request).await,
            };
            if reply(&mut writer, response).await.is_err() {
                return;
            }
        }
    }

    /// The policy hook belongs to the app that started this daemon. Nothing
    /// else on this account may answer for it.
    fn policy_seat(&self) -> Result<policy_host::Seat, DaemonResponse> {
        let bridge = self.service.policy_host.as_ref();
        let bridge = bridge.filter(|_| self.is_embedded_host).ok_or_else(|| {
            DaemonResponse::err(
                "only the app that embeds this daemon can be its policy host",
                77,
            )
        })?;
        bridge
            .claim()
            .map_err(|error| DaemonResponse::err(error, 65))
    }

    /// `cua-driver session list|start|stop`.
    async fn session(&self, args: Option<Value>) -> Result<Value, String> {
        let Service { sdk, sessions, .. } = &self.service;
        let args = args.unwrap_or_default();
        let name = || args["name"].as_str().ok_or("session needs a name");
        match args["action"].as_str() {
            Some("list") => Ok(sessions.list()),
            Some("start") => {
                sessions.start(sdk, name()?)?;
                Ok(json!({"session": name()?, "started": true}))
            }
            Some("stop") => {
                let stopped = sessions.stop(name()?).await;
                Ok(json!({"session": name()?, "stopped": stopped}))
            }
            _ => Err("session needs an action: list, start or stop".into()),
        }
    }

    /// The surface a versioned `session_begin` asks for.
    fn lane_surface(&self, request: DaemonRequest) -> Result<lanes::Surface, DaemonResponse> {
        if !self.is_fresh() || request.session_id.is_some() {
            return Err(DaemonResponse::err(
                "session already bound or caller-supplied identity",
                65,
            ));
        }
        request
            .args
            .and_then(|args| serde_json::from_value::<lanes::Hello>(args).ok())
            .filter(|hello| hello.version == lanes::VERSION)
            .map(|hello| hello.surface)
            .ok_or_else(|| DaemonResponse::err("invalid daemon protocol or grant", 65))
    }

    async fn answer(&mut self, request: DaemonRequest) -> DaemonResponse {
        let sdk = &self.service.sdk;
        match request.method.as_str() {
            "metadata" => daemon_metadata_response(
                sdk,
                #[cfg(target_os = "macos")]
                self.service.display_frame_root.is_some(),
            ),
            "list" => DaemonResponse::ok(sdk.daemon_tools_list().await),
            "describe" => {
                let name = request.name.as_deref().unwrap_or("");
                sdk.describe(name)
                    .map(DaemonResponse::ok)
                    .unwrap_or_else(|| DaemonResponse::err(format!("Unknown tool: {name}"), 64))
            }
            "policy_status" => {
                DaemonResponse::ok(policy_status(self.service.policy_host.as_deref()))
            }
            "session" => respond(self.session(request.args).await, 64),
            "call" => {
                #[cfg(target_os = "macos")]
                if request.name.as_deref() == Some("get_window_state") {
                    if let Some(root) = self.service.display_frame_root.clone() {
                        let window = request
                            .window_frame_path
                            .as_deref()
                            .map(|path| window_frame_handoff(root.clone(), path, &request));
                        let display = request
                            .display_frame_path
                            .as_deref()
                            .map(|path| display_frame_handoff(root.clone(), path, &request));
                        if window.is_some() || display.is_some() {
                            return run_with_frame_handoffs(
                                window,
                                display,
                                cua_driver_live::invoke_daemon_tool(sdk, request),
                            )
                            .await;
                        }
                    }
                }
                cua_driver_live::invoke_daemon_tool(sdk, request).await
            }
            "trusted_session_begin" | "trusted_session_resume" => {
                self.begin_trusted_session(request).await
            }
            "trusted_session_call" => {
                let Some(trusted) = &self.trusted else {
                    return DaemonResponse::err(
                        "this accepted connection has no trusted session binding",
                        77,
                    );
                };
                let name = request.name.unwrap_or_default();
                let arguments = request.args.unwrap_or_else(empty_object);
                match trusted.session.call_tool_json(&name, arguments).await {
                    Ok(reply) => respond(
                        cua_driver_core::mcp_result::readable_by_client(reply).map_err(|error| {
                            format!("trusted session returned invalid result: {error}")
                        }),
                        70,
                    ),
                    Err(error) => DaemonResponse::err(error.to_string(), 77),
                }
            }
            "trusted_session_end" => {
                if let Some(trusted) = &self.trusted {
                    if let Err(error) = end_trusted_connection(trusted).await {
                        return DaemonResponse::err(error, 77);
                    }
                }
                if let Some(trusted) = self.trusted.take() {
                    trusted.session.close();
                }
                DaemonResponse::ok(json!({"closed": true}))
            }
            "sessions_list" => DaemonResponse::ok(sdk.operator_sessions_json()),
            "session_begin" if self.is_fresh() => {
                self.control_session = request.session_id;
                DaemonResponse::ok(json!({"session_begin": true}))
            }
            "session_end" => {
                // Released proxies may explicitly end a session on another connection.
                if let Some(sid) = request.session_id.as_deref() {
                    if sdk.end_transport_sessions(sid) == 0 {
                        if let Err(error) = sdk.end_session(sid).await {
                            tracing::warn!("legacy session_end failed: {error}");
                        }
                    }
                }
                DaemonResponse::ok(json!({"session_end": true}))
            }
            other => DaemonResponse::err(format!("Unknown method: {other}"), 65),
        }
    }

    async fn begin_trusted_session(&mut self, request: DaemonRequest) -> DaemonResponse {
        if !self.is_embedded_host {
            return DaemonResponse::err(
                "trusted service sessions require the original authenticated embedded host connection",
                77,
            );
        }
        if !self.is_fresh() {
            return DaemonResponse::err(
                "this accepted connection already owns a trusted session",
                65,
            );
        }
        let Service { sdk, resumable, .. } = &self.service;
        let bound = if request.method == "trusted_session_begin" {
            request
                .args
                .ok_or_else(|| "trusted_session_begin omitted options".to_owned())
                .and_then(|options| {
                    serde_json::from_value(options)
                        .map_err(|error| format!("invalid trusted session options: {error}"))
                })
                .and_then(|options| {
                    let transport = format!("trusted-{}", uuid::Uuid::new_v4());
                    bind_trusted_connection(sdk, options, transport)
                })
        } else {
            let credential = request
                .args
                .as_ref()
                .and_then(|args| args["resume_credential"].as_str())
                .filter(|credential| !credential.is_empty());
            let Some(credential) = credential else {
                return DaemonResponse::err("trusted_session_resume omitted resume credential", 65);
            };
            resume_trusted_connection(sdk, resumable, credential).await
        };
        let bound = bound.map(|trusted| {
            let credential = trusted.resume_credential.clone();
            self.trusted = Some(trusted);
            json!({
                "bound": true,
                "connection_bound": true,
                "resume_credential": credential,
            })
        });
        respond(bound, 77)
    }

    /// EOF, pipe break and write failure all release the same owner.
    async fn release(self) {
        if let Some(sid) = self.control_session {
            self.service.sdk.end_transport_sessions(&sid);
        }
        if let Some(trusted) = self.trusted {
            detach_trusted_connection(&self.service.resumable, trusted).await;
        }
    }
}

/// Whether a shutdown request may stop this process.
fn check_shutdown(request: &DaemonRequest) -> Result<(), DaemonResponse> {
    if request.method == "shutdown" {
        return Ok(());
    }
    let expected = request
        .args
        .as_ref()
        .and_then(|args| args["expected_pid"].as_u64())
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid != 0)
        .ok_or_else(|| {
            DaemonResponse::err(
                "shutdown_if_pid requires a positive integer expected_pid",
                64,
            )
        })?;
    let actual = std::process::id();
    if expected != actual {
        return Err(DaemonResponse::err(
            format!("daemon pid mismatch (expected {expected}, found {actual})"),
            1,
        ));
    }
    Ok(())
}

/// The per-request display-frame handoff for an accepted `display_frame_path`.
/// `display_frame_info` is reused only when it validates as a supported
/// version; otherwise it is dropped and the capture asks WindowServer itself.
#[cfg(target_os = "macos")]
fn display_frame_handoff(
    root: std::path::PathBuf,
    path: &str,
    request: &DaemonRequest,
) -> cua_driver_core::desktop_state::DisplayFrameHandoff {
    cua_driver_core::desktop_state::DisplayFrameHandoff {
        root,
        path: std::path::PathBuf::from(path),
        info: request
            .display_frame_info
            .as_ref()
            .and_then(cua_driver_core::display_frame_info::DisplayFrameInfo::from_value),
    }
}

/// The per-request window-frame handoff for an accepted `window_frame_path`.
/// `window_frame_info` is kept only when it validates as a supported version;
/// otherwise it is dropped so the capture skips the staged window frame and
/// falls through cleanly.
#[cfg(target_os = "macos")]
fn window_frame_handoff(
    root: std::path::PathBuf,
    path: &str,
    request: &DaemonRequest,
) -> cua_driver_core::desktop_state::WindowFrameHandoff {
    cua_driver_core::desktop_state::WindowFrameHandoff {
        root,
        path: std::path::PathBuf::from(path),
        info: request
            .window_frame_info
            .as_ref()
            .and_then(cua_driver_core::window_frame_info::WindowFrameInfo::from_value),
    }
}

/// Scope `future` with the optional single-use window-frame and display-frame
/// handoffs. Nesting the inner scope inside an `async` block ensures it inherits
/// the outer task-local dispatch context instead of overwriting it.
#[cfg(target_os = "macos")]
async fn run_with_frame_handoffs<F: std::future::Future>(
    window: Option<cua_driver_core::desktop_state::WindowFrameHandoff>,
    display: Option<cua_driver_core::desktop_state::DisplayFrameHandoff>,
    future: F,
) -> F::Output {
    use cua_driver_core::desktop_state::Dispatch;
    match (window, display) {
        (Some(window), Some(display)) => {
            Dispatch::with_window_frame_handoff(window, async move {
                Dispatch::with_display_frame(display, future).await
            })
            .await
        }
        (Some(window), None) => Dispatch::with_window_frame_handoff(window, future).await,
        (None, Some(display)) => Dispatch::with_display_frame(display, future).await,
        (None, None) => future.await,
    }
}

fn daemon_metadata_response(
    sdk: &SdkAdapter,
    #[cfg(target_os = "macos")] display_frame_handoff: bool,
) -> DaemonResponse {
    let mut metadata = cua_driver_core::daemon::current_daemon_metadata();
    metadata.permissions_pending = sdk.permissions_pending_result().is_some();
    #[cfg(target_os = "macos")]
    {
        let readiness = platform_macos::capture::capture_readiness();
        metadata.capture_ready = Some(readiness.ready);
        metadata.capture_ready_reason = readiness.reason;
        metadata.capture_warmup_ms = readiness.warmup_ms;
        if display_frame_handoff {
            metadata.display_frame_handoff = Some(true);
            metadata.display_frame_info_version =
                Some(cua_driver_core::display_frame_info::DISPLAY_FRAME_INFO_VERSION);
            metadata.window_frame_handoff = Some(true);
            metadata.window_frame_info_version =
                Some(cua_driver_core::window_frame_info::WINDOW_FRAME_INFO_VERSION);
        }
    }
    DaemonResponse::ok(serde_json::to_value(metadata).expect("daemon metadata is serializable"))
}

/// What `status`, `doctor` and an embedding app read about this daemon.
fn policy_status(policy_host: Option<&Bridge>) -> Value {
    let mut status = cua_driver_core::HostPolicy::status_json();
    if policy_host.is_some_and(Bridge::is_required) && status["policy"].is_object() {
        status["policy"]["require_hook"] = json!(true);
    }
    status["policy_host"] = json!(match policy_host {
        None => "unavailable",
        Some(bridge) if bridge.is_attached() => "attached",
        Some(_) => "detached",
    });
    #[cfg(target_os = "macos")]
    {
        let readiness = platform_macos::capture::capture_readiness();
        status["capture_ready"] = json!(readiness.ready);
        if let Some(reason) = readiness.reason {
            status["capture_ready_reason"] = json!(reason);
        }
        if let Some(warmup_ms) = readiness.warmup_ms {
            status["capture_warmup_ms"] = json!(warmup_ms);
        }
    }
    status
}

#[derive(Clone, Debug)]
struct TrustedResumeRecord {
    options: cua_driver_sdk::TrustedSessionOptions,
    transport_session: String,
    expires_at: Instant,
}

struct TrustedConnectionSession {
    session: Arc<cua_driver_sdk::CuaDriverSession>,
    options: cua_driver_sdk::TrustedSessionOptions,
    transport_session: String,
    resume_credential: String,
}

type TrustedResumeRegistry = Arc<Mutex<HashMap<String, TrustedResumeRecord>>>;

fn resume_expiry(options: &cua_driver_sdk::TrustedSessionOptions) -> Instant {
    Instant::now() + Duration::from_secs(options.idle_ttl_seconds.max(1))
}

fn bind_trusted_connection(
    sdk: &SdkAdapter,
    options: cua_driver_sdk::TrustedSessionOptions,
    transport_session: String,
) -> Result<TrustedConnectionSession, String> {
    let session = sdk.create_trusted_session_for_transport(options.clone(), &transport_session)?;
    Ok(TrustedConnectionSession {
        session,
        options,
        transport_session,
        resume_credential: format!("resume-{}", uuid::Uuid::new_v4()),
    })
}

async fn resume_trusted_connection(
    sdk: &SdkAdapter,
    registry: &TrustedResumeRegistry,
    credential: &str,
) -> Result<TrustedConnectionSession, String> {
    let record = take_trusted_resume_record(registry, credential).await?;
    bind_trusted_connection(sdk, record.options, record.transport_session)
}

async fn take_trusted_resume_record(
    registry: &TrustedResumeRegistry,
    credential: &str,
) -> Result<TrustedResumeRecord, String> {
    // Remove before validation so every presented credential is single use,
    // including expired or otherwise invalid attempts.
    let now = Instant::now();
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
    let now = Instant::now();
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
            json!({"session": connection.options.public_session}).to_string(),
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

#[cfg(test)]
mod shutdown_tests {
    use super::{check_shutdown, DaemonRequest};

    fn shutdown_request(expected_pid: serde_json::Value) -> DaemonRequest {
        DaemonRequest {
            args: Some(serde_json::json!({"expected_pid": expected_pid})),
            ..DaemonRequest::new("shutdown_if_pid")
        }
    }

    #[test]
    fn pid_bound_shutdown_accepts_only_the_current_process() {
        assert!(check_shutdown(&shutdown_request(std::process::id().into())).is_ok());

        let wrong_pid = if std::process::id() == 1 { 2 } else { 1 };
        let response = check_shutdown(&shutdown_request(wrong_pid.into())).unwrap_err();
        assert!(response.error.unwrap().contains("daemon pid mismatch"));
    }

    #[test]
    fn pid_bound_shutdown_rejects_malformed_pid() {
        let response = check_shutdown(&shutdown_request(serde_json::json!("1"))).unwrap_err();
        assert_eq!(response.exit_code, Some(64));
    }
}

#[cfg(all(test, unix))]
mod session_tests {
    //! A `call` for an ended session must be refused loudly: a silent success
    //! would hide that nothing ran, and running it would recreate state the
    //! cleanup already removed. Only `start_session` revives the label.

    use super::{DaemonRequest, DaemonResponse};
    use crate::test_support::TestDaemon;
    use serde_json::{json, Value};
    use std::sync::atomic::Ordering;

    /// A request of one transport, about one public session label.
    fn request(
        method: &str,
        name: Option<&str>,
        label: Option<&str>,
        transport: Option<&str>,
    ) -> DaemonRequest {
        DaemonRequest {
            name: name.map(str::to_owned),
            args: label.map(|label| json!({ "session": label })),
            session_id: transport.map(str::to_owned),
            ..DaemonRequest::new(method)
        }
    }

    fn call(tool: &str, label: Option<&str>, transport: &str) -> DaemonRequest {
        request("call", Some(tool), label, Some(transport))
    }

    fn probe(label: Option<&str>, transport: &str) -> DaemonRequest {
        call("list_windows", label, transport)
    }

    fn ran(response: &DaemonResponse) -> bool {
        response.ok && response.result.as_ref().unwrap()["isError"] != true
    }

    /// The refusal inside an `ok` envelope, as the in-process runtime
    /// returns it.
    fn refusal(response: &DaemonResponse) -> Value {
        assert!(response.ok && !ran(response), "{response:?}");
        response.result.as_ref().unwrap()["structuredContent"]["refusal"].clone()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_ended_session_is_gated_until_it_starts_again() {
        let _guard = crate::test_runtime_lock().lock().await;
        let (_driver, sdk, calls) = crate::probe_sdk().await;
        let daemon = TestDaemon::start(sdk).await;
        let session = "gate-test-session";

        let unknown = daemon.send(call("get_active_window", None, session)).await;
        assert_eq!((unknown.ok, unknown.exit_code), (false, Some(64)));
        assert_eq!(
            unknown.error.as_deref(),
            Some("Unknown tool: get_active_window")
        );

        assert!(ran(&daemon.send(probe(None, session)).await));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let end = request("session_end", None, None, Some(session));
        assert!(daemon.send(end).await.ok);
        let ended = refusal(&daemon.send(probe(None, session)).await);
        assert_eq!(ended["code"], "session_ended");
        assert_eq!(
            ended["message"],
            "this transport's unnamed session has ended; call start_session without a session label to start a new one"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "a refused call ran");

        let start = call("start_session", Some(session), session);
        assert!(daemon.send(start).await.ok);
        assert!(ran(&daemon.send(probe(None, session)).await));
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        daemon.stop().await;
    }

    /// Each `cua-driver mcp` process is its own transport. A label its
    /// sessions used must not stay poisoned for the next process once that
    /// one has closed, while a label it ended explicitly still needs
    /// `start_session`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_closed_transports_session_labels_are_reusable() {
        let _guard = crate::test_runtime_lock().lock().await;
        let (_driver, sdk, calls) = crate::probe_sdk().await;
        let daemon = TestDaemon::start(sdk).await;
        let (a, b) = ("transport-a", "transport-b");

        // Transport A uses two labels and explicitly ends one of them.
        assert!(ran(&daemon.send(probe(Some("calc"), a)).await));
        assert!(ran(&daemon.send(probe(Some("done"), a)).await));
        let end = call("end_session", Some("done"), a);
        assert!(ran(&daemon.send(end).await));
        let ended = refusal(&daemon.send(probe(Some("done"), a)).await);
        assert_eq!(ended["code"], "session_ended");

        // A's process exits. Its late call stays refused, but B may reuse the
        // label A never ended.
        let closed = request("session_end", None, None, Some(a));
        assert!(daemon.send(closed).await.ok);
        assert!(!ran(&daemon.send(probe(Some("calc"), a)).await));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(ran(&daemon.send(probe(Some("calc"), b)).await));
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        // The label A ended explicitly needs `start_session` from anyone.
        let ended = refusal(&daemon.send(probe(Some("done"), b)).await);
        assert_eq!(ended["code"], "session_ended");
        assert_eq!(
            ended["message"],
            "session 'done' has ended; call start_session with session 'done' to start it again, or use a new session label"
        );
        let start = call("start_session", Some("done"), b);
        assert!(ran(&daemon.send(start).await));
        assert!(ran(&daemon.send(probe(Some("done"), b)).await));
        assert_eq!(calls.load(Ordering::SeqCst), 4);

        daemon.stop().await;
    }

    /// A label a live `cua-driver mcp` process started is refused to a
    /// `cua-driver call` as held by another connection, not as ended, and
    /// runs for the CLI once the MCP process has closed (#4724).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_live_label_held_by_another_transport_is_refused_as_owned_not_ended() {
        let _guard = crate::test_runtime_lock().lock().await;
        let (_driver, sdk, calls) = crate::probe_sdk().await;
        let daemon = TestDaemon::start(sdk).await;
        let (mcp, cli, label) = ("mcp-owned-test", "cli-owned-test", Some("ra-transport"));

        assert!(daemon.send(call("start_session", label, mcp)).await.ok);
        assert!(ran(&daemon.send(probe(label, mcp)).await));
        let owned = refusal(&daemon.send(probe(label, cli)).await);
        assert_eq!(
            owned,
            json!({
                "code": "session_owned_by_other_transport",
                "message": "session 'ra-transport' is live on another connection (mcp_stdio); make this call from that connection, or use a new session label here",
                "owner_transport": "mcp_stdio",
            })
        );
        let start = daemon.send(call("start_session", label, cli)).await;
        assert_eq!(refusal(&start), owned);
        let result = start.result.unwrap().to_string();
        assert!(
            result.contains("make this call from that connection, or use a new session label"),
            "{result}"
        );
        for private in [mcp, cli, "__cua_runtime_"] {
            assert!(!result.contains(private), "{private} leaked: {result}");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "a refused call ran");

        // Once the MCP process closes, the CLI's next call starts the label.
        let closed = request("session_end", None, None, Some(mcp));
        assert!(daemon.send(closed).await.ok);
        assert!(ran(&daemon.send(probe(label, cli)).await));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        // The closed transport binds no label again, so a second MCP
        // connection checks the reverse direction.
        let reverse = daemon
            .send(call("start_session", label, "mcp-second"))
            .await;
        let reverse = refusal(&reverse);
        assert_eq!(reverse["code"], "session_owned_by_other_transport");
        assert_eq!(reverse["owner_transport"], "cli");
        assert!(ran(&daemon.send(call("start_session", label, cli)).await));
        daemon.stop().await;
    }
}

#[cfg(all(test, unix))]
mod disconnect_tests {
    use super::*;
    use crate::serve::listener::Listener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;
    use tokio::time::timeout;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn eof_cancels_the_batch_between_steps_on_both_call_paths() {
        static STEPS: AtomicUsize = AtomicUsize::new(0);
        static FIRST: tokio::sync::Notify = tokio::sync::Notify::const_new();

        fn register(wire: &mut cua_driver_core::wire::Wire) {
            let key = wire.get_def("press_key").unwrap().clone();
            // The simulated window has no desktop to inspect on a headless host.
            wire.lock_probe = Some(Arc::new(|_| Ok(())));
            wire.prompt_probe = Some(Arc::new(|target| {
                assert_eq!((target.pid, target.window_id), (Some(42), Some(7)));
                Ok(())
            }));
            wire.register_handler(key, |_| async {
                if STEPS.fetch_add(1, Ordering::SeqCst) == 0 {
                    #[cfg(target_os = "macos")]
                    platform_macos::key_focus_guard::KEY_FOCUS
                        .detach(None, Instant::now() + Duration::from_secs(30));
                    FIRST.notify_one();
                }
                cua_driver_core::protocol::ToolResult::text("pressed")
            });
        }

        let _guard = crate::test_runtime_lock().lock().await;
        let (_driver, sdk) = crate::test_support::host_sdk(register).await;
        let (service, _shutdown) = Service::new(sdk, None);
        let dir = cua_driver_testkit::socket_tempdir().unwrap();
        let path = dir.path().join("d.sock");
        let mut listener = Listener::bind(path.to_str().unwrap(), None).unwrap();
        for method in ["call", "trusted_session_call"] {
            STEPS.store(0, Ordering::SeqCst);
            let mut socket = BufReader::new(UnixStream::connect(&path).await.unwrap());
            let mut client = listener.accept().await.unwrap();
            // The test host and daemon share a process instead of a parent/child pair.
            client.is_embedded_host = method == "trusted_session_call";
            let server = tokio::spawn(service.clone().serve(client));
            if method == "trusted_session_call" {
                let options = cua_driver_sdk::TrustedSessionOptions {
                    public_session: "eof-test".into(),
                    ttl_seconds: 60,
                    idle_ttl_seconds: 30,
                };
                let begin = json!({"method":"trusted_session_begin","args":options});
                socket
                    .write_all(&lanes::line(&begin, lanes::MAX_REPLY).unwrap())
                    .await
                    .unwrap();
                let mut line = String::new();
                timeout(Duration::from_secs(5), socket.read_line(&mut line))
                    .await
                    .unwrap()
                    .unwrap();
                assert!(
                    serde_json::from_str::<DaemonResponse>(&line).unwrap().ok,
                    "{line}"
                );
            }
            let batch = json!({"method":method, "name":"run_steps", "args":{
                "pid":42, "window_id":7, "delay_ms":300,
                "steps":[{"press_key":{"key":"a"}},{"press_key":{"key":"b"}},{"press_key":{"key":"c"}}]
            }});
            let mut bytes = lanes::line(&batch, lanes::MAX_REPLY).unwrap();
            if method == "trusted_session_call" {
                // Neither a queued request nor a partial line may hide EOF.
                bytes.extend_from_slice(b"{\"method\":\"metadata\"}\n{\"method\":");
            }
            socket.write_all(&bytes).await.unwrap();
            let mut early = String::new();
            tokio::select! {
                () = FIRST.notified() => {}
                read = socket.read_line(&mut early) => panic!("{method} ended before first key: {read:?} {early}"),
                () = tokio::time::sleep(Duration::from_secs(5)) => panic!("{method} did not send a key"),
            }
            #[cfg(target_os = "macos")]
            assert!(platform_macos::key_focus_guard::KEY_FOCUS.has_detached());
            drop(socket);
            timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap();
            #[cfg(target_os = "macos")]
            assert!(!platform_macos::key_focus_guard::KEY_FOCUS.has_detached());
            // A trusted call crosses the SDK executor. Let both delays elapse
            // to catch a worker detached by dropping just its reply channel.
            tokio::time::sleep(Duration::from_millis(650)).await;
            assert_eq!(STEPS.load(Ordering::SeqCst), 1, "{method}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn persistent_calls_keep_complete_and_partial_pipelined_lines_in_order() {
        let _guard = crate::test_runtime_lock().lock().await;
        let (_driver, sdk, calls) = crate::probe_sdk().await;
        let daemon = crate::test_support::TestDaemon::start(sdk).await;
        let mut socket = BufReader::new(UnixStream::connect(daemon.socket()).await.unwrap());
        let call = |n| {
            format!(
                "{}\n",
                json!({"method":"call","name":"list_windows","args":{
                    "structured":{"windows":[],"sequence":n}
                }})
            )
        };
        let third = call(3);
        let (start, end) = third.split_at(12);
        socket
            .write_all(format!("{}{}{start}", call(1), call(2)).as_bytes())
            .await
            .unwrap();
        for expected in 1..=3 {
            if expected == 3 {
                socket.write_all(end.as_bytes()).await.unwrap();
            }
            let mut line = String::new();
            timeout(Duration::from_secs(5), socket.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            let reply: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(
                reply["result"]["structuredContent"]["sequence"], expected,
                "{line}"
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        drop(socket);
        daemon.stop().await;
    }
}

#[cfg(all(test, unix))]
mod reply_tests {
    //! The bytes a client reads for one `call`, and what they cost.

    use super::DaemonRequest;
    use crate::test_support::TestDaemon;
    use serde_json::{json, Value};
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::time::{Duration, Instant};

    fn probe(args: Value) -> Vec<u8> {
        let request = DaemonRequest {
            name: Some("list_windows".into()),
            args: Some(args),
            observation_origin: Some(cua_driver_core::daemon::ToolObservationOrigin::Direct),
            ..DaemonRequest::new("call")
        };
        let mut line = serde_json::to_vec(&request).unwrap();
        line.push(b'\n');
        line
    }

    fn window(id: u64) -> Value {
        json!({"window_id": id, "pid": 7, "app_name": "Notes", "title": format!("Note \"{id}\"\n"),
            "bounds": {"x": 10.5, "y": -0.1, "width": 1e3, "height": 24.0},
            "is_on_screen": true, "z_index": null})
    }

    /// A client must not be able to tell how the daemon carries a reply. The
    /// expected lines were read from a daemon that still rendered and parsed
    /// each reply on the way.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reply_reaches_the_client_byte_for_byte() {
        let _guard = crate::test_runtime_lock().lock().await;
        let (_driver, sdk, _calls) = crate::probe_sdk().await;
        let daemon = TestDaemon::start(sdk).await;
        for (args, expected) in [
            (
                json!({}),
                r#"{"ok":true,"result":{"content":[{"text":"probe ran","type":"text"}]}}"#,
            ),
            (
                json!({"image_len": 16}),
                r#"{"ok":true,"result":{"content":[{"text":"probe ran","type":"text"},{"data":"iVBORw0KiVBORw0K","mimeType":"image/png","type":"image"}]}}"#,
            ),
            (
                json!({"structured": {"windows": [window(3)]}}),
                r#"{"ok":true,"result":{"content":[{"text":"probe ran","type":"text"}],"structuredContent":{"windows":[{"app_name":"Notes","bounds":{"height":24.0,"width":1000.0,"x":10.5,"y":-0.1},"is_on_screen":true,"pid":7,"title":"Note \"3\"\n","window_id":3,"z_index":null}]}}}"#,
            ),
            (
                json!({"structured": {"windows": []}, "is_error": true}),
                r#"{"ok":true,"result":{"content":[{"text":"probe ran","type":"text"}],"isError":true,"structuredContent":{"windows":[]}}}"#,
            ),
            (
                json!({"nesting": 130}),
                r#"{"ok":false,"error":"list_windows returned invalid SDK result JSON: recursion limit exceeded at line 1 column 204","exit_code":1}"#,
            ),
        ] {
            let socket = daemon.socket();
            let line = tokio::task::spawn_blocking(move || {
                let mut stream = std::os::unix::net::UnixStream::connect(socket).unwrap();
                stream.write_all(&probe(args)).unwrap();
                let mut line = String::new();
                BufReader::new(stream).read_line(&mut line).unwrap();
                line
            })
            .await
            .unwrap();
            assert_eq!(line.strip_suffix('\n'), Some(expected));
        }
        daemon.stop().await;
    }

    /// Run with `cargo test --release -p cua-driver reply_latency -- --ignored --nocapture`.
    #[ignore = "local transport microbenchmark"]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reply_latency() {
        const MIB: usize = 1024 * 1024;
        let _guard = crate::test_runtime_lock().lock().await;
        let (_driver, sdk, _calls) = crate::probe_sdk().await;
        let daemon = TestDaemon::start(sdk).await;
        let socket = daemon.socket();
        tokio::task::spawn_blocking(move || {
            let windows: Vec<Value> = (0..400).map(window).collect();
            for (label, args, rounds) in [
                ("text only", json!({}), 5000),
                (
                    "400 windows",
                    json!({"structured": {"windows": windows}}),
                    500,
                ),
                ("1 MiB screenshot", json!({"image_len": MIB}), 200),
                ("3 MiB screenshot", json!({"image_len": 3 * MIB}), 200),
            ] {
                let request = probe(args);
                let mut stream = std::os::unix::net::UnixStream::connect(&socket).unwrap();
                let mut reader = BufReader::with_capacity(MIB, stream.try_clone().unwrap());
                let mut line = Vec::with_capacity(4 * MIB);
                let mut times = Vec::<Duration>::with_capacity(rounds);
                for round in 0..rounds + rounds / 10 {
                    line.clear();
                    let started = Instant::now();
                    stream.write_all(&request).unwrap();
                    reader.read_until(b'\n', &mut line).unwrap();
                    if round >= rounds / 10 {
                        times.push(started.elapsed());
                    }
                }
                assert!(line.starts_with(br#"{"ok":true"#));
                times.sort_unstable();
                println!(
                    "{label:<18} reply {:>8} B  p50 {:>10.3?}  p90 {:>10.3?}",
                    line.len(),
                    times[rounds / 2],
                    times[rounds * 9 / 10],
                );
            }
        })
        .await
        .unwrap();
        daemon.stop().await;
    }
}

#[cfg(test)]
mod permission_gate_tests {
    use super::bind_trusted_connection;
    use std::sync::atomic::Ordering;

    fn refusal_code(result: &serde_json::Value) -> Option<&str> {
        result.pointer("/structuredContent/refusal/code")?.as_str()
    }

    /// A pending gate answers `permissions_pending` even for an unknown tool,
    /// an ended session or a call policy would refuse. Each of those
    /// keeps its own answer once the gate opens.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn socket_permissions_pending_wins_over_every_other_refusal() {
        use super::DaemonRequest;
        let _guard = crate::test_runtime_lock().lock().await;
        let (driver, sdk, calls) = crate::probe_sdk().await;
        let daemon = crate::test_support::TestDaemon::start(sdk).await;
        let call = |tool: &str, args, session: Option<&str>| DaemonRequest {
            name: Some(tool.to_owned()),
            args: Some(args),
            session_id: session.map(str::to_owned),
            ..DaemonRequest::new("call")
        };
        let probe = |session| call("list_windows", serde_json::json!({}), session);
        let ended = Some("pending-ended-session");
        let unknown = || call("no_such_tool", serde_json::json!({}), None);
        let own_process_click = || {
            let own_process = serde_json::json!({"pid": std::process::id(), "x": 1, "y": 1});
            call("click", own_process, None)
        };

        assert!(daemon.send(probe(ended)).await.ok);
        let end = DaemonRequest {
            session_id: ended.map(str::to_owned),
            ..DaemonRequest::new("session_end")
        };
        assert!(daemon.send(end).await.ok);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        driver.set_awaiting_permissions(true);
        let mut proxied = probe(None);
        proxied.observation_origin = Some(cua_driver_core::daemon::ToolObservationOrigin::McpProxy);
        let proxied = daemon.send(proxied).await;
        assert!(proxied.ok, "MCP clients get the refusal as a tool result");
        assert_eq!(
            refusal_code(&proxied.result.unwrap()),
            Some("permissions_pending")
        );
        for request in [probe(None), unknown(), probe(ended), own_process_click()] {
            let pending = daemon.send(request).await;
            assert_eq!((pending.ok, pending.exit_code), (false, Some(75)));
            let error = pending.error.unwrap();
            assert!(error.starts_with("permissions_pending:"), "{error}");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "a pending call ran");

        driver.set_awaiting_permissions(false);
        let refused = daemon.send(probe(ended)).await;
        assert!(refused.ok, "{:?}", refused.error);
        assert_eq!(
            refusal_code(&refused.result.unwrap()),
            Some("session_ended")
        );
        for (request, code, text) in [
            (unknown(), 64, "Unknown tool: no_such_tool"),
            (own_process_click(), 1, "input to its own process"),
        ] {
            let refused = daemon.send(request).await;
            assert_eq!(refused.exit_code, Some(code), "{:?}", refused.error);
            let error = refused.error.unwrap();
            assert!(error.contains(text), "{error}");
        }
        let open = daemon.send(probe(None)).await;
        assert!(open.ok, "{:?}", open.error);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        daemon.stop().await;
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_late_grant_reopens_tool_calls_without_a_restart() {
        let _guard = crate::test_runtime_lock().lock().await;
        let (driver, _sdk, calls) = crate::probe_sdk().await;
        let call = || driver.call_tool("list_windows".into(), "{}".into());
        let refused = |result: cua_driver_sdk::ToolResult| {
            let value: serde_json::Value = serde_json::from_str(&result.raw_json).unwrap();
            refusal_code(&value) == Some("permissions_pending")
        };

        driver.set_awaiting_permissions(true);
        assert!(
            crate::serve::settle_permission_gate(driver.clone(), true, || unreachable!()).is_none()
        );
        assert!(!refused(call().await.unwrap()));

        driver.set_awaiting_permissions(true);
        crate::serve::settle_permission_gate(driver.clone(), false, || {
            anyhow::bail!("not granted")
        })
        .expect("a timed-out gate keeps polling")
        .join()
        .unwrap();
        assert!(refused(call().await.unwrap()));

        crate::serve::settle_permission_gate(driver.clone(), false, || Ok(()))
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
            ttl_seconds: 60,
            idle_ttl_seconds: 30,
        };
        // The `trusted_session_call` arm calls this bound session directly.
        let connection = bind_trusted_connection(&sdk, options, "trusted-pending".into())
            .expect("bind trusted session");
        let call = || {
            connection
                .session
                .call_tool("list_windows".into(), "{}".into())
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
}

#[cfg(test)]
mod trusted_resume_tests {
    use super::{take_trusted_resume_record, TrustedResumeRecord, TrustedResumeRegistry};
    use cua_driver_sdk::TrustedSessionOptions;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio::sync::Mutex;

    fn record(expires_at: Instant, transport_session: &str) -> TrustedResumeRecord {
        TrustedResumeRecord {
            options: TrustedSessionOptions {
                public_session: "public-test".into(),
                ttl_seconds: 60,
                idle_ttl_seconds: 30,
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

#[cfg(all(test, target_os = "macos"))]
mod display_frame_metadata_tests {
    use super::{daemon_metadata_response, Service};
    use std::path::PathBuf;
    use std::sync::Arc;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn metadata_advertises_display_frame_handoff_only_when_enabled() {
        let _guard = crate::test_runtime_lock().lock().await;
        let (_driver, sdk, _calls) = crate::probe_sdk().await;
        let (default_service, _) = Service::new(Arc::clone(&sdk), None);
        assert!(default_service.display_frame_root.is_none());
        let without = daemon_metadata_response(&sdk, false);
        assert!(without.ok);
        let without = without.result.unwrap();
        assert!(without.get("display_frame_handoff").is_none());
        assert!(without.get("display_frame_info_version").is_none());
        assert!(without.get("window_frame_handoff").is_none());
        assert!(without.get("window_frame_info_version").is_none());

        let (custom_service, _) = Service::new(Arc::clone(&sdk), None);
        let custom_service =
            custom_service.with_display_frame_root(Some(PathBuf::from("/var/tmp/sockdir")));
        assert!(custom_service.display_frame_root.is_some());
        let with = daemon_metadata_response(&sdk, true);
        assert!(with.ok);
        let with = with.result.unwrap();
        assert_eq!(with["display_frame_handoff"], true);
        assert_eq!(with["display_frame_info_version"], 1);
        assert_eq!(with["window_frame_handoff"], true);
        assert_eq!(with["window_frame_info_version"], 1);
    }

    #[test]
    fn handoff_keeps_only_valid_display_frame_info() {
        use cua_driver_core::daemon::DaemonRequest;
        let valid = serde_json::json!({
            "version": 1,
            "display": {
                "id": 1, "x": 0.0, "y": 0.0, "width": 1280.0, "height": 800.0,
                "pixel_width": 2560, "pixel_height": 1600, "scale": 2.0
            }
        });
        let request = |info: Option<serde_json::Value>| DaemonRequest {
            display_frame_path: Some("/var/tmp/sockdir/stage/frame.png".into()),
            display_frame_info: info,
            ..DaemonRequest::new("call")
        };
        let root = PathBuf::from("/var/tmp/sockdir");
        let path = "/var/tmp/sockdir/stage/frame.png";

        let with = super::display_frame_handoff(root.clone(), path, &request(Some(valid.clone())));
        assert_eq!(with.root, root);
        assert_eq!(with.path, PathBuf::from(path));
        assert_eq!(
            with.info.expect("valid info kept").display.pixel_width,
            2560
        );

        let mut unsupported = valid;
        unsupported["version"] = serde_json::json!(2);
        for info in [None, Some(unsupported), Some(serde_json::json!("x"))] {
            let handoff = super::display_frame_handoff(root.clone(), path, &request(info));
            assert_eq!(handoff.info, None);
            assert_eq!(
                handoff.path,
                PathBuf::from(path),
                "the frame itself is still used"
            );
        }
    }

    #[test]
    fn handoff_keeps_only_valid_window_frame_info() {
        use cua_driver_core::daemon::DaemonRequest;
        let valid = serde_json::json!({
            "version": 1,
            "window": {
                "window_id": 42, "pid": 1234, "layer": 0,
                "x": 10.0, "y": 20.0, "width": 400.0, "height": 300.0
            },
            "pixel_width": 800,
            "pixel_height": 600,
            "scale": 2.0,
            "captured_uptime_ns": 99_000_000u64
        });
        let request = |info: Option<serde_json::Value>| DaemonRequest {
            window_frame_path: Some("/var/tmp/sockdir/stage/window.png".into()),
            window_frame_info: info,
            ..DaemonRequest::new("call")
        };
        let root = PathBuf::from("/var/tmp/sockdir");
        let path = "/var/tmp/sockdir/stage/window.png";

        let with = super::window_frame_handoff(root.clone(), path, &request(Some(valid.clone())));
        assert_eq!(with.root, root);
        assert_eq!(with.path, PathBuf::from(path));
        assert_eq!(with.info.expect("valid info kept").pixel_width, 800);

        let mut unsupported = valid;
        unsupported["version"] = serde_json::json!(2);
        for info in [None, Some(unsupported), Some(serde_json::json!("x"))] {
            let handoff = super::window_frame_handoff(root.clone(), path, &request(info));
            assert_eq!(handoff.info, None);
            assert_eq!(handoff.path, PathBuf::from(path));
        }
    }

    #[tokio::test]
    async fn run_with_frame_handoffs_preserves_both_when_present() {
        use cua_driver_core::desktop_state::{
            spawn_blocking, Dispatch, DisplayFrameHandoff, WindowFrameHandoff,
        };
        let root = PathBuf::from("/var/tmp/sockdir");
        let win = WindowFrameHandoff {
            root: root.clone(),
            path: root.join("stage/window.png"),
            info: None,
        };
        let disp = DisplayFrameHandoff {
            root: root.clone(),
            path: root.join("stage/display.png"),
            info: None,
        };
        let (got_w, got_d) =
            super::run_with_frame_handoffs(Some(win.clone()), Some(disp.clone()), async {
                let w = spawn_blocking(Dispatch::take_window_frame).await.unwrap();
                let d = spawn_blocking(Dispatch::take_display_frame).await.unwrap();
                (w, d)
            })
            .await;
        assert_eq!(got_w, Some(win));
        assert_eq!(got_d, Some(disp));
    }
}

#[cfg(all(test, unix))]
mod endpoint_tests {
    use super::*;
    use crate::test_support::TestDaemon;

    async fn ask(daemon: &TestDaemon, method: &str, args: Value) -> DaemonResponse {
        let args = Some(args);
        daemon
            .send(DaemonRequest {
                args,
                ..DaemonRequest::new(method)
            })
            .await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sessions_are_listed_started_and_stopped_by_name() {
        let _guard = crate::test_runtime_lock().lock().await;
        let (_driver, sdk, _calls) = crate::probe_sdk().await;
        let daemon = TestDaemon::start(sdk).await;
        let names = async || -> Vec<String> {
            let list = ask(&daemon, "session", json!({"action":"list"})).await;
            let rows = list.result.unwrap()["sessions"].as_array().unwrap().clone();
            let names = rows.iter().map(|row| row["session"].as_str().unwrap());
            names.map(str::to_owned).collect()
        };
        assert!(names().await.is_empty());
        let started = ask(&daemon, "session", json!({"action":"start","name":"mail"})).await;
        assert_eq!(
            started.result.unwrap(),
            json!({"session":"mail","started":true})
        );
        assert_eq!(names().await, ["mail"]);
        for stopped in [true, false] {
            let reply = ask(&daemon, "session", json!({"action":"stop","name":"mail"})).await;
            assert_eq!(reply.result.unwrap()["stopped"], stopped);
        }
        assert!(names().await.is_empty());
        for bad in [
            json!({}),
            json!({"action":"start"}),
            json!({"action":"start","name":" "}),
            json!({"action":"end","name":"mail"}),
        ] {
            let refused = ask(&daemon, "session", bad.clone()).await;
            assert_eq!(refused.exit_code, Some(64), "{bad}");
        }
        daemon.stop().await;
    }

    /// The permission engine is gone from the wire, not hidden behind it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retired_methods_are_unknown_and_policy_is_read_only() {
        let _guard = crate::test_runtime_lock().lock().await;
        let (_driver, sdk, _calls) = crate::probe_sdk().await;
        let daemon = TestDaemon::start(sdk).await;
        for method in [
            "authorization_status",
            "grant_challenge",
            "grant_authorization",
            "revoke_authorization",
        ] {
            let error = ask(&daemon, method, json!({})).await.error.unwrap();
            assert_eq!(error, format!("Unknown method: {method}"));
        }
        let status = ask(&daemon, "policy_status", json!({}))
            .await
            .result
            .unwrap();
        assert_eq!(status["policy_valid"], true);
        assert_eq!(status["policy"]["desktop"], true);
        assert_eq!(status["policy_host"], "unavailable");
        // Any program of this user can connect. None can become the host.
        let refused = ask(&daemon, policy_host::METHOD, json!({})).await;
        assert_eq!(refused.exit_code, Some(77), "{refused:?}");
        daemon.stop().await;
    }

    /// The same socket, answered by the app that embeds the daemon.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_embedding_app_decides_about_every_call_over_the_socket() {
        use crate::serve::listener::Listener;
        use cua_driver_core::{HostAction, HostDecision, HostPolicyHook};

        struct NoLists;
        #[async_trait::async_trait]
        impl HostPolicyHook for NoLists {
            async fn decide(&self, action: &HostAction) -> HostDecision {
                match action.verb.as_str() {
                    "list_windows" if action.read_only => HostDecision::Deny {
                        reason: "not now".into(),
                    },
                    _ => HostDecision::Allow,
                }
            }
        }

        let _guard = crate::test_runtime_lock().lock().await;
        let bridge = Bridge::new(false);
        let (_driver, sdk, calls) = crate::test_support::hooked_sdk(bridge.clone()).await;
        let (service, _shutdown) = Service::new(sdk.clone(), Some(bridge));
        let dir = cua_driver_testkit::socket_tempdir().unwrap();
        let path = dir.path().join("d.sock");
        let path = path.to_str().unwrap().to_owned();
        let mut listener = Listener::bind(&path, None).unwrap();
        let server = tokio::spawn(async move {
            loop {
                let mut client = listener.accept().await.unwrap();
                // Host and daemon share a process here.
                client.is_embedded_host = true;
                tokio::spawn(service.clone().serve(client));
            }
        });
        let call = || {
            let request = DaemonRequest {
                name: Some("list_windows".into()),
                args: Some(json!({})),
                ..DaemonRequest::new("call")
            };
            cua_driver_live::invoke_daemon_tool(&sdk, request)
        };
        let refusal = |reply: DaemonResponse| {
            let text = serde_json::to_string(&reply).unwrap();
            assert!(text.contains("denied_by_host"), "{text}");
            text
        };
        assert!(call().await.ok, "no host has asked to decide yet");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        let answering = policy_host::attach(&path, Arc::new(NoLists)).await.unwrap();
        let answering = tokio::spawn(answering);
        assert!(refusal(call().await).contains("not now"));
        assert!(policy_host::attach(&path, Arc::new(NoLists)).await.is_err());

        answering.abort();
        let _ = answering.await;
        refusal(call().await);
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a refused call ran"
        );
        server.abort();
        sdk.shutdown().await.unwrap();
    }
}

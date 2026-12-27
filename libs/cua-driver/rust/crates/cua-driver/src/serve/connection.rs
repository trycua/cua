// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One accepted connection: read request lines, answer each, and release
//! whatever the connection owned when it ends.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cua_driver_core::daemon::{DaemonClientKind, ToolObservationOrigin};
use cua_driver_core::ipc::lanes;
use cua_driver_core::protocol::{Response, ResponseBody};
use cua_driver_core::server::{StdioExecutionPath, ToolObservationTimer};
use cua_driver_core::session::{SessionClientKind, SessionToolContext, SessionTransport};
use serde_json::{json, Value};
use tokio::sync::{oneshot, Mutex};

use super::grants::{self, GrantCoordinator};
use super::listener::Client;
use super::{DaemonRequest, DaemonResponse};
use crate::sdk_adapter::SdkAdapter;
use crate::telemetry::Transport;

/// State every connection of one daemon shares.
#[derive(Clone)]
pub(super) struct Service {
    sdk: Arc<SdkAdapter>,
    shutdown: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    resumable: TrustedResumeRegistry,
    pub(super) grants: GrantCoordinator,
}

impl Service {
    /// The receiver resolves once a client asks the daemon to shut down.
    pub(super) fn new(sdk: Arc<SdkAdapter>) -> (Self, oneshot::Receiver<()>) {
        let (shutdown, requested) = oneshot::channel();
        let service = Self {
            sdk,
            shutdown: Arc::new(Mutex::new(Some(shutdown))),
            resumable: TrustedResumeRegistry::default(),
            grants: GrantCoordinator::new(),
        };
        (service, requested)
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

impl Connection {
    fn is_fresh(&self) -> bool {
        self.control_session.is_none() && self.trusted.is_none()
    }

    async fn run(
        &mut self,
        reader: impl tokio::io::AsyncRead + Unpin + Send + 'static,
        mut writer: lanes::ServerWriter,
    ) {
        let mut lines = lanes::Lines::new(tokio::io::BufReader::new(reader), lanes::MAX_REPLY);
        while let Ok(Some(line)) = lines.next().await {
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
                "mcp_envelope_stream" if self.is_fresh() => {
                    let sdk = self.service.sdk.clone();
                    let _ = crate::mcp_envelope::accept(sdk, lines.into_inner(), writer).await;
                    return;
                }
                "session_begin" if request.args.is_some() => match self.lane_surface(request) {
                    Ok(surface) => {
                        let sdk = self.service.sdk.clone();
                        let _ = crate::live::accept(sdk, surface, lines.into_inner(), writer, true)
                            .await;
                        return;
                    }
                    Err(refusal) => refusal,
                },
                // Released clients use the same actor without the v1 frame handoff.
                "packed_mcp_stream" if self.is_fresh() => {
                    match serde_json::from_value(request.args.unwrap_or_else(empty_object)) {
                        Ok(grant) => {
                            let sdk = self.service.sdk.clone();
                            let surface = lanes::Surface::Live(grant);
                            let _ = crate::live::accept(
                                sdk,
                                surface,
                                lines.into_inner(),
                                writer,
                                false,
                            )
                            .await;
                            return;
                        }
                        Err(_) => DaemonResponse::err("invalid packed MCP grant", 65),
                    }
                }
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
                _ => self.answer(request).await,
            };
            if reply(&mut writer, response).await.is_err() {
                return;
            }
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
            "metadata" => daemon_metadata_response(sdk),
            "list" => DaemonResponse::ok(sdk.daemon_tools_list().await),
            "describe" => {
                let name = request.name.as_deref().unwrap_or("");
                sdk.describe(name)
                    .map(DaemonResponse::ok)
                    .unwrap_or_else(|| DaemonResponse::err(format!("Unknown tool: {name}"), 64))
            }
            "authorization_status" => {
                DaemonResponse::ok(service_authorization_status(self.is_embedded_host))
            }
            "grant_challenge" | "grant_authorization" => {
                if let Err(refusal) = grants::check_grant_ipc_allowed(
                    cua_driver_core::authorization::configured_permission_mode(),
                    cua_driver_core::embedded_mode(),
                    self.is_embedded_host,
                    self.is_fresh(),
                ) {
                    return refusal;
                }
                let args = request.args.unwrap_or_else(empty_object);
                let result = if request.method == "grant_challenge" {
                    self.service.grants.challenge(args).await
                } else {
                    self.service.grants.authorize(args).await
                };
                result.map_or_else(|refusal| refusal, DaemonResponse::ok)
            }
            "revoke_authorization" => {
                let args = request.args.unwrap_or_default();
                respond(grants::revoke(sdk, &args).await, 64)
            }
            "call" => invoke_daemon_tool(sdk, request).await,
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
                match trusted.session.call_tool(name, arguments.to_string()).await {
                    Ok(result) => respond(
                        serde_json::from_str(&result.raw_json).map_err(|error| {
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

/// What telemetry records about a `call` whose client declared its origin.
struct Observation {
    timer: ToolObservationTimer,
    transport: Transport,
    session: Option<SessionToolContext>,
}

impl Observation {
    fn finish(self, result: Value) -> Value {
        let response = Response::ok(Value::Null, result);
        let outcome = self.timer.finish(&response);
        if let Some(session) = self.session {
            session.complete(&outcome);
        }
        crate::telemetry::capture_tool_completed(outcome, self.transport);
        match response.body {
            ResponseBody::Result { result } => result,
            ResponseBody::Error { .. } => unreachable!("constructed ok response"),
        }
    }

    /// A call that never produced a tool result does not complete its session.
    fn fail(mut self, exit_code: i32) {
        self.session = None;
        self.finish(json!({
            "content": [],
            "isError": true,
            "structuredContent": { "exit_code": exit_code },
        }));
    }
}

/// Who observes this call, and as what. Legacy callers did not declare
/// ownership. Leaving them unobserved preserves the legacy proxy as the single
/// emitter during rollout; current direct callers explicitly select `Direct`.
fn observed_as(
    request: &DaemonRequest,
) -> Option<(Transport, SessionTransport, SessionClientKind)> {
    Some(match request.observation_origin? {
        ToolObservationOrigin::McpProxy => (
            Transport::McpStdio,
            SessionTransport::McpStdio,
            SessionClientKind::Mcp,
        ),
        ToolObservationOrigin::Direct => (
            Transport::Daemon,
            SessionTransport::Daemon,
            match request.client_kind {
                Some(DaemonClientKind::Cli) => SessionClientKind::Cli,
                Some(DaemonClientKind::PythonSdk) => SessionClientKind::PythonSdk,
                Some(DaemonClientKind::TypescriptSdk) => SessionClientKind::TypescriptSdk,
                Some(DaemonClientKind::Unknown) | None => SessionClientKind::Direct,
            },
        ),
    })
}

pub(crate) async fn invoke_daemon_tool(
    sdk: &Arc<SdkAdapter>,
    request: DaemonRequest,
) -> DaemonResponse {
    if let Some(refusal) = sdk.permissions_pending_result() {
        return permissions_pending_response(request.observation_origin, refusal);
    }
    let observed_as = observed_as(&request);
    let tool_name = request.name.unwrap_or_default();
    let known_tool = sdk.is_known_tool(&tool_name);
    let mut args = request.args.unwrap_or_else(empty_object);
    cua_driver_core::tool_args::sanitize_reserved_args(&mut args);
    let transport_session = request.session_id.as_deref();
    let effective_session =
        cua_driver_core::tool_args::apply_session_identity(&mut args, transport_session);
    let mut observation = observed_as.map(|(transport, ..)| Observation {
        timer: ToolObservationTimer::start_with_operation(
            tool_name.clone(),
            cua_driver_core::server::tool_operation(&tool_name, Some(&args)),
            known_tool,
            true,
            StdioExecutionPath::DirectDaemon,
        ),
        transport,
        session: None,
    });
    let finish = |observation: Option<Observation>, result: Value| {
        DaemonResponse::ok(match observation {
            Some(observation) => observation.finish(result),
            None => result,
        })
    };
    let fail = |observation: Option<Observation>, error: String, exit_code: i32| {
        if let Some(observation) = observation {
            observation.fail(exit_code);
        }
        DaemonResponse::err(error, exit_code)
    };

    if let Some(sid) = &effective_session {
        if !is_session_lifecycle_tool(&tool_name) && sdk.is_session_ended(sid, transport_session) {
            // An unnamed call's lifecycle id is the transport session, which
            // is not a label the caller can pass back to start_session.
            let public_label = (transport_session != Some(sid)).then_some(sid.as_str());
            // The same tool result the in-process runtime returns, so every
            // socket client can branch on the `session_ended` code.
            let refusal =
                serde_json::to_value(cua_driver_core::tool::session_ended_refusal(public_label))
                    .expect("tool result is serializable");
            return finish(observation, refusal);
        }
    }
    if !known_tool {
        return fail(observation, format!("Unknown tool: {tool_name}"), 64);
    }
    if let Err(error) = cua_driver_core::authorization::authorize_tool_call(&tool_name, &args) {
        return fail(observation, error.to_string(), 1);
    }
    if let (Some(observation), Some((_, transport, client))) = (&mut observation, observed_as) {
        observation.session = sdk.begin_tool_call(&tool_name, &args, transport, client);
    }
    match sdk.invoke_raw(&tool_name, args).await {
        Ok(result) => finish(observation, result),
        Err(error) => fail(observation, error, 1),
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

/// Whether `tool_name` manages session lifecycle and so must be EXEMPT from the
/// resurrection guard. `start_session` revives an ended id (the explicit,
/// caller-intended way to reuse one) and `end_session` is idempotent — both
/// would be wrongly rejected if the guard gated them on an already-ended id.
pub(crate) fn is_session_lifecycle_tool(tool_name: &str) -> bool {
    matches!(tool_name, "start_session" | "end_session")
}

/// A pending gate answers before every other socket refusal (unknown tool,
/// ended session, authorization). Direct socket clients read it as a
/// retryable transport error (`EX_TEMPFAIL`). The MCP proxy forwards tool
/// results, so it gets the structured `permissions_pending` refusal instead.
fn permissions_pending_response(
    request_origin: Option<ToolObservationOrigin>,
    refusal: Value,
) -> DaemonResponse {
    if request_origin == Some(ToolObservationOrigin::McpProxy) {
        return DaemonResponse::ok(refusal);
    }
    let message = refusal
        .pointer("/structuredContent/refusal/message")
        .and_then(Value::as_str)
        .unwrap_or("permissions_pending")
        .to_owned();
    DaemonResponse::err(message, 75)
}

fn daemon_metadata_response(sdk: &SdkAdapter) -> DaemonResponse {
    let mut metadata = cua_driver_core::daemon::current_daemon_metadata();
    metadata.permissions_pending = sdk.permissions_pending_result().is_some();
    #[cfg(target_os = "macos")]
    {
        let readiness = platform_macos::capture::capture_readiness();
        metadata.capture_ready = Some(readiness.ready);
        metadata.capture_ready_reason = readiness.reason;
        metadata.capture_warmup_ms = readiness.warmup_ms;
    }
    DaemonResponse::ok(serde_json::to_value(metadata).expect("daemon metadata is serializable"))
}

fn service_authorization_status(trusted_host_connection: bool) -> Value {
    let mut status = cua_driver_core::authorization::status_json_with_provider(None);
    let object = status
        .as_object_mut()
        .expect("authorization status is always an object");
    #[cfg(target_os = "macos")]
    {
        let readiness = platform_macos::capture::capture_readiness();
        object.insert("capture_ready".into(), json!(readiness.ready));
        if let Some(reason) = readiness.reason {
            object.insert("capture_ready_reason".into(), json!(reason));
        }
        if let Some(warmup_ms) = readiness.warmup_ms {
            object.insert("capture_warmup_ms".into(), json!(warmup_ms));
        }
    }
    if trusted_host_connection {
        object.extend([
            ("session_mode_delegation_enabled".into(), json!(true)),
            ("session_mode_delegation_ready".into(), json!(true)),
            ("session_mode_delegation_blocker".into(), Value::Null),
            (
                "session_mode_binding".into(),
                json!("authenticated_embedded_host_connection"),
            ),
        ]);
    }
    status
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
    driver: Arc<cua_driver_sdk::CuaDriver>,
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

    use crate::serve::{run_serve, send_request, DaemonRequest};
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
            name: Some("probe".into()),
            args: Some(serde_json::json!({})),
            session_id: sid.map(|s| s.to_owned()),
            ..DaemonRequest::new("call")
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
            name: Some("get_active_window".into()),
            args: Some(serde_json::json!({})),
            session_id: Some(sid.to_owned()),
            ..DaemonRequest::new("call")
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
            session_id: Some(sid.to_owned()),
            ..DaemonRequest::new("session_end")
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
            name: Some("start_session".into()),

            // The public lifecycle label is caller-declared. The transport
            // session id is cleanup metadata and cannot grant authority.
            args: Some(serde_json::json!({ "session": s3b.clone() })),
            session_id: Some(s3b),
            ..DaemonRequest::new("call")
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
            args: Some(serde_json::json!({"all": true})),
            ..DaemonRequest::new("revoke_authorization")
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
        let shutdown = DaemonRequest::new("shutdown");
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
                name: name.map(str::to_owned),
                args: label.map(|label| serde_json::json!({ "session": label })),
                session_id: Some(transport.to_owned()),
                ..DaemonRequest::new(method)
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
                name: name.map(str::to_owned),
                args: label.map(|label| serde_json::json!({ "session": label })),
                session_id: Some(transport.to_owned()),
                ..DaemonRequest::new(method)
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
        assert!(result["content"].as_array().unwrap().iter().any(|item| {
            item["text"].as_str().is_some_and(|text| {
                text.contains("make this call from that connection, or use a new session label")
            })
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
        use crate::serve::{run_serve, send_request, DaemonRequest, ToolObservationOrigin};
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
                name: name.map(str::to_owned),
                args,
                session_id: session.map(str::to_owned),
                ..DaemonRequest::new(method)
            };
        let ended = "pending-ended-session";
        let probe = |session| {
            request(
                "call",
                Some("list_windows"),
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
        let call = || driver.call_tool("list_windows".into(), "{}".into());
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
                crate::serve::run_serve(sdk.clone(), &socket, None)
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
                "serve::connection::permission_gate_tests::socket_trusted_session_call_waits_for_the_permission_gate",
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
                name: name.map(str::to_owned),
                args,
                ..super::DaemonRequest::new(method)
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
                })
                .unwrap(),
            ),
        );
        assert!(bound.ok, "parent peer must bind: {:?}", bound.error);

        let pending = tool_result(send("trusted_session_call", Some("list_windows"), probe()));
        assert_eq!(refusal_code(&pending), Some("permissions_pending"));

        let mut stdin = child.0.stdin.take().unwrap();
        writeln!(stdin, "open").unwrap();
        // A refused call never reaches the tool, so polling keeps the
        // child's exactly-once count meaningful.
        let opened = loop {
            let result = tool_result(send("trusted_session_call", Some("list_windows"), probe()));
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
        let _ = crate::serve::send_request(&socket, &super::DaemonRequest::new("shutdown"));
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
            name: Some("browser_cdp".into()),
            args: Some(serde_json::json!({})),
            session_id: Some("bounded-session".into()),
            observation_origin: origin,
            ..DaemonRequest::new("call")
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

#[cfg(test)]
mod service_authorization_status_tests {
    use super::service_authorization_status;

    #[test]
    fn only_an_embedded_authenticated_service_reports_binding_ready() {
        let standalone = service_authorization_status(false);
        assert_eq!(standalone["session_mode_delegation_ready"], false);
        #[cfg(target_os = "macos")]
        assert_eq!(standalone["capture_ready"], false);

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

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One accepted connection: read request lines, answer each, and release
//! whatever the connection owned when it ends.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cua_driver_core::ipc::lanes;
use cua_driver_core::wire::DelegatedSessionRequest;
use cua_driver_live::SdkAdapter;
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};
use tokio::sync::{oneshot, Mutex};

use super::grants::{self, GrantCoordinator};
use super::listener::Client;
use super::{DaemonRequest, DaemonResponse};

/// State every connection of one daemon shares.
#[derive(Clone)]
pub(super) struct Service {
    sdk: Arc<SdkAdapter>,
    shutdown: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    resumable: TrustedResumeRegistry,
    pub(super) grants: GrantCoordinator,
    #[cfg(target_os = "macos")]
    display_frame_root: Option<std::path::PathBuf>,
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
    /// One policy and grant lifetime per accepted control connection.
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
                        let sdk = self.service.sdk.clone();
                        let _ = cua_driver_live::accept(sdk, surface, ahead.chain(reader), writer)
                            .await;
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

    async fn answer(&mut self, mut request: DaemonRequest) -> DaemonResponse {
        let sdk = &self.service.sdk;
        let permissions = sdk.driver().local_permissions().expect("local service");
        // Only this accepted stream can address a server-issued control id.
        if request
            .session_id
            .as_deref()
            .is_some_and(cua_driver_core::driver::Permissions::issued)
            || request.session_id.is_some()
                && matches!(request.method.as_str(), "status" | "set_policy")
        {
            return DaemonResponse::err("cannot select another connection's session", 77);
        }
        let bind = matches!(
            request.method.as_str(),
            "status" | "set_policy" | "list" | "describe"
        ) || request.method == "call"
            && request
                .name
                .as_deref()
                .is_some_and(|name| sdk.is_known_tool(name));
        // Legacy one-shot proxies may name their own lifecycle. An accepted
        // stream always uses the server's id, even if a caller repeats a label.
        if bind && (self.control_session.is_some() || request.session_id.is_none()) {
            if self.trusted.is_some() {
                return DaemonResponse::err("connection already bound", 77);
            }
            let id = self
                .control_session
                .get_or_insert_with(|| format!("control-{}", uuid::Uuid::new_v4()));
            request.session_id = Some(id.clone());
        }

        match request.method.as_str() {
            "metadata" => daemon_metadata_response(
                sdk,
                #[cfg(target_os = "macos")]
                self.service.display_frame_root.is_some(),
            ),
            "set_policy" | "status" if self.control_session.is_some() => {
                let client = permissions.client(self.control_session.as_deref());
                if request.method == "set_policy" {
                    let policy = match cua_driver_core::Policy::parse(
                        &request.args.unwrap_or_default().to_string(),
                    ) {
                        Ok(policy) => policy,
                        Err(error) => return DaemonResponse::err(error, 64),
                    };
                    client.set_policy(policy);
                }
                DaemonResponse::ok(json!(sdk.driver().local_status(&client)))
            }
            "list" => {
                let mut list = sdk.daemon_tools_list().await;
                let policies =
                    permissions.policies(&permissions.client(request.session_id.as_deref()));
                if let Some(tools) = list["tools"].as_array_mut() {
                    tools.retain(|t| {
                        t["name"]
                            .as_str()
                            .is_some_and(|name| policies.listable(name))
                    });
                }
                DaemonResponse::ok(list)
            }
            "describe" => {
                let name = request.name.as_deref().unwrap_or("");
                sdk.describe(name)
                    .filter(|_| {
                        permissions
                            .policies(&permissions.client(request.session_id.as_deref()))
                            .listable(name)
                    })
                    .map(DaemonResponse::ok)
                    .unwrap_or_else(|| DaemonResponse::err(format!("Unknown tool: {name}"), 64))
            }
            "authorization_status" => {
                let client = match &self.control_session {
                    Some(id) => permissions.client(Some(id)),
                    // A fresh operator can inspect daemon-wide startup grants
                    // even when no single client's live grants can be selected.
                    None => permissions
                        .operator_client()
                        .unwrap_or_else(|_| permissions.local.clone()),
                };
                let mut status = json!(sdk.driver().local_status(&client));
                service_authorization_status(&client, self.is_embedded_host, &mut status);
                DaemonResponse::ok(status)
            }
            "grant_challenge" | "grant_authorization" => {
                if let Err(refusal) = grants::check_grant_ipc_allowed(
                    cua_driver_core::embedded_mode(),
                    self.is_embedded_host,
                    self.is_fresh(),
                ) {
                    return refusal;
                }
                let args = request.args.unwrap_or_else(empty_object);
                let client = match permissions.operator_client() {
                    Ok(client) => client,
                    Err(e) => return DaemonResponse::err(e, 77),
                };
                if Arc::ptr_eq(&client, &permissions.local) {
                    return DaemonResponse::err(
                        "live grants require exactly one connected client",
                        77,
                    );
                }
                let policies = permissions.policies(&client);
                if !policies.listable("browser_prepare")
                    || client.active_grants().iter().any(|g| {
                        g.source == cua_driver_core::policy::GrantSource::Startup
                            && g.scope == "all"
                    })
                {
                    return DaemonResponse::err(
                        "live grant is unavailable under the current policy or startup grant",
                        77,
                    );
                }
                let result = if request.method == "grant_challenge" {
                    self.service.grants.challenge(args, policies).await
                } else {
                    self.service
                        .grants
                        .authorize(args, &permissions, &client)
                        .await
                };
                result.map_or_else(|refusal| refusal, DaemonResponse::ok)
            }
            "revoke_authorization" => {
                let args = request.args.unwrap_or_default();
                respond(grants::revoke(sdk, &args).await, 64)
            }
            "call" => {
                #[cfg(target_os = "macos")]
                if request.name.as_deref() == Some("get_window_state") {
                    if let (Some(root), Some(path)) = (
                        self.service.display_frame_root.clone(),
                        request.display_frame_path.as_deref(),
                    ) {
                        let handoff = display_frame_handoff(root, path, &request);
                        return cua_driver_core::desktop_state::Dispatch::with_display_frame(
                            handoff,
                            cua_driver_live::invoke_daemon_tool(sdk, request),
                        )
                        .await;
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
                // Closing a transport is a host lifecycle action. Cleanup
                // never depends on admission of the end_session tool.
                if let Some(trusted) = self.trusted.take() {
                    trusted.session.close();
                }
                DaemonResponse::ok(json!({"closed": true}))
            }
            "sessions_list" => DaemonResponse::ok(sdk.operator_sessions_json()),
            "session_begin" if self.is_fresh() => {
                let id = format!("control-{}", uuid::Uuid::new_v4());
                permissions.client(Some(&id));
                self.control_session = Some(id);
                DaemonResponse::ok(json!({"session_begin": true}))
            }
            "session_end" => {
                // Released proxies may explicitly end a session on another connection.
                if let Some(sid) = self
                    .control_session
                    .take()
                    .or(request.session_id)
                    .as_deref()
                {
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
                .and_then(|options| bind_trusted_connection(sdk, options))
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
        }
    }
    DaemonResponse::ok(serde_json::to_value(metadata).expect("daemon metadata is serializable"))
}

fn service_authorization_status(
    client: &cua_driver_core::driver::Client,
    trusted_host_connection: bool,
    status: &mut Value,
) {
    let grants = client.active_grants();
    let launch: Vec<_> = grants
        .iter()
        .filter(|g| g.source == cua_driver_core::policy::GrantSource::Startup)
        .map(|g| &g.grant)
        .collect();
    status["launch_grants"] = json!(launch);
    status["active_grants"] = json!(grants);
    status["trusted_session_binding"] = json!(trusted_host_connection);
    #[cfg(target_os = "macos")]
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
}

#[derive(Debug)]
struct TrustedResumeRecord {
    request: DelegatedSessionRequest,
    expires_at: Instant,
}

struct TrustedConnectionSession {
    session: Arc<cua_driver_sdk::CuaDriverSession>,
    request: DelegatedSessionRequest,
    resume_credential: String,
}

type TrustedResumeRegistry = Arc<Mutex<HashMap<String, TrustedResumeRecord>>>;

fn bind_trusted_connection(
    sdk: &SdkAdapter,
    options: cua_driver_sdk::TrustedSessionOptions,
) -> Result<TrustedConnectionSession, String> {
    let request = DelegatedSessionRequest {
        public_session: options.public_session,
        transport_session: format!("trusted-{}", uuid::Uuid::new_v4()),
        policy: options
            .policy
            .as_deref()
            .map(cua_driver_core::Policy::parse)
            .transpose()?
            .unwrap_or_else(cua_driver_core::Policy::allow_all),
    };
    bind(sdk, request)
}

fn bind(
    sdk: &SdkAdapter,
    request: DelegatedSessionRequest,
) -> Result<TrustedConnectionSession, String> {
    // Clone the compiled document with its original Instant. Re-parsing
    // the options on reconnect would restart the authorization lifetime.
    let session = sdk
        .driver()
        .create_trusted_session_for_transport(request.clone())
        .map_err(|e| e.to_string())?;
    Ok(TrustedConnectionSession {
        session,
        request,
        resume_credential: format!("resume-{}", uuid::Uuid::new_v4()),
    })
}

async fn resume_trusted_connection(
    sdk: &SdkAdapter,
    registry: &TrustedResumeRegistry,
    credential: &str,
) -> Result<TrustedConnectionSession, String> {
    bind(
        sdk,
        take_trusted_resume_record(registry, credential)
            .await?
            .request,
    )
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
        records.retain(|_, candidate| {
            candidate.expires_at > now && !candidate.request.policy.expired()
        });
        record
    }
    .ok_or_else(|| "trusted session resume credential is unavailable or already used".to_owned())?;
    if now >= record.expires_at || record.request.policy.expired() {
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
    records
        .retain(|_, candidate| candidate.expires_at > now && !candidate.request.policy.expired());
    let idle = connection
        .request
        .policy
        .idle_timeout
        .unwrap_or(60)
        .min(3600);
    records.insert(
        connection.resume_credential,
        TrustedResumeRecord {
            expires_at: now + Duration::from_secs(idle),
            request: connection.request,
        },
    );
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
    async fn ended_session_and_runtime_revocation_are_gated() {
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

        // Revoking everything ends the session for the adapter's own record
        // as well, and suspends the runtime for calls without a label.
        let revoke_all = DaemonRequest {
            args: Some(json!({"all": true})),
            ..DaemonRequest::new("revoke_authorization")
        };
        assert!(daemon.send(revoke_all).await.ok);
        let revoked = refusal(&daemon.send(probe(None, session)).await);
        assert_eq!(revoked["code"], "session_ended");
        let anonymous = request("call", Some("list_windows"), None, None);
        let suspended = refusal(&daemon.send(anonymous).await);
        assert_eq!(suspended["code"], "authorization_suspended");
        assert_eq!(calls.load(Ordering::SeqCst), 2, "a revoked call ran");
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
        let (service, _shutdown) = Service::new(sdk);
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
                    policy: None,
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

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_controls_follow_one_socket_and_a_shared_disk_floor() {
        use cua_driver_core::policy::{GrantScope, GrantSource};
        use cua_driver_sdk::{CuaDriver, DriverError};
        use std::{fs, sync::Arc, time::Duration};

        const ALLOW: &str = r#"{"version":3,"rules":[{"tool":"*","decision":"allow"}]}"#;
        const DENY: &str = r#"{"rules":[]}"#;
        let _guard = crate::test_runtime_lock().lock().await;
        let (host, sdk, calls) = crate::probe_sdk().await;
        let daemon = crate::test_support::TestDaemon::start(sdk.clone()).await;
        let policy = daemon.socket().with_file_name("policy.json");
        fs::write(&policy, ALLOW).unwrap();
        let permissions = host.local_permissions().unwrap();
        crate::serve::watch_floor(&permissions, policy.clone());
        let connect = || CuaDriver::connect(Some(daemon.socket().display().to_string())).unwrap();
        let first = connect();
        let probe = |driver: Arc<CuaDriver>| async move {
            driver
                .call_tool("list_windows".into(), "{}".into())
                .await
                .unwrap()
        };

        host.set_awaiting_permissions(true);
        assert!(first.daemon_status().await.unwrap().permissions_pending);
        host.set_awaiting_permissions(false);
        assert!(!first.daemon_status().await.unwrap().permissions_pending);
        let client = permissions.operator_client().unwrap();
        assert!(!Arc::ptr_eq(&client, &permissions.local));
        let grant = || {
            client
                .grant(GrantScope::All, None, GrantSource::Live)
                .unwrap()
        };
        grant();
        assert_eq!(first.daemon_status().await.unwrap().grant_count, 1);
        let operator_status = || daemon.send(super::DaemonRequest::new("authorization_status"));
        let status = operator_status().await.result.unwrap();
        assert_eq!(status["grant_count"], 1);
        assert_eq!(status["active_grants"][0]["source"], "live");
        assert_eq!(status["launch_grants"], serde_json::json!([]));
        for method in ["status", "set_policy", "session_begin", "call"] {
            let request = super::DaemonRequest {
                session_id: Some("mcp-control-forged".into()),
                ..super::DaemonRequest::new(method)
            };
            let rejected = daemon.send(request).await;
            assert_eq!(rejected.exit_code, Some(77));
            assert_eq!(
                rejected.error.as_deref(),
                Some("cannot select another connection's session")
            );
        }
        let second = connect();
        assert_eq!(second.daemon_status().await.unwrap().grant_count, 0);
        assert!(permissions.operator_client().is_err());
        let status = operator_status().await.result.unwrap();
        assert_eq!(status["permissions_pending"], false);
        assert_eq!(status["grant_count"], 0);
        for invalid in [
            "{}",
            r#"{"version":4,"rules":[]}"#,
            r#"{"rules":[],"idle_timout":1}"#,
        ] {
            assert!(matches!(
                first.set_policy(invalid.into()).await,
                Err(DriverError::Configuration { .. })
            ));
        }
        assert_eq!(first.daemon_status().await.unwrap().grant_count, 1);
        first.set_policy(DENY.into()).await.unwrap();
        assert_eq!(first.daemon_status().await.unwrap().grant_count, 0);
        assert_eq!(
            probe(first.clone()).await.error_code.as_deref(),
            Some("permission_denied")
        );
        assert!(!probe(second.clone()).await.is_error);
        let inventory = |s: String| serde_json::from_str::<serde_json::Value>(&s).unwrap();
        assert_eq!(
            inventory(first.list_tools_json().await.unwrap())["tools"],
            serde_json::json!([])
        );
        let list = inventory(second.list_tools_json().await.unwrap());
        assert!(list["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["name"] != "set_policy" && t["name"] != "status"));
        first.set_policy(ALLOW.into()).await.unwrap();
        assert!(!probe(first.clone()).await.is_error);

        for content in [
            Some(
                r#"{"rules":[{"tool":"*","decision":"allow"}],"excluded_apps":{"exclude_pids":[42]}}"#,
            ),
            Some("{"),
            None,
            Some(DENY),
        ] {
            match content {
                Some(bytes) => fs::write(&policy, bytes).unwrap(),
                None => fs::remove_file(&policy).unwrap(),
            }
            for driver in [&first, &second] {
                let result = probe(driver.clone()).await;
                assert_eq!(
                    result.error_code.as_deref(),
                    Some("permission_denied"),
                    "{}",
                    result.raw_json
                );
                if content.is_some_and(|s| s.contains("excluded_apps")) {
                    assert!(result.raw_json.contains("exclusion_unavailable"));
                }
            }
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        fs::write(&policy, ALLOW).unwrap();
        assert!(!probe(first.clone()).await.is_error);
        assert!(!probe(second.clone()).await.is_error);
        grant();
        first.shutdown().await.unwrap();
        second.shutdown().await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while client.grant_count() != 0
                || !permissions
                    .operator_client()
                    .is_ok_and(|c| Arc::ptr_eq(&c, &permissions.local))
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("EOF must detach both clients and clear their grants");
        assert_eq!(
            sdk.operator_sessions_json()["sessions"],
            serde_json::json!([])
        );
        assert!(matches!(
            first.daemon_status().await,
            Err(DriverError::Shutdown)
        ));
        daemon.stop().await;
    }

    /// A pending gate answers `permissions_pending` even for an unknown tool,
    /// an ended session or a call authorization would refuse. Each of those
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
        let unauthorized = || {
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
        for request in [probe(None), unknown(), probe(ended), unauthorized()] {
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
        let refused = daemon.send(unknown()).await;
        assert_eq!(refused.exit_code, Some(64));
        assert_eq!(refused.error.as_deref(), Some("Unknown tool: no_such_tool"));
        let refused = daemon.send(unauthorized()).await;
        assert_eq!(
            refusal_code(&refused.result.unwrap()),
            Some("permission_denied")
        );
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
    async fn resume_preserves_the_first_deadline_and_issues_a_fresh_binding() {
        use super::{detach_trusted_connection, resume_trusted_connection, TrustedResumeRegistry};
        let _guard = crate::test_runtime_lock().lock().await;
        let (driver, sdk, _) = crate::probe_sdk().await;
        let options = cua_driver_sdk::TrustedSessionOptions {
            public_session: "ttl-test".into(),
            policy: Some(
                r#"{"ttl":1,"rules":[{"tool":"list_windows","decision":"allow"}]}"#.into(),
            ),
        };
        let registry = TrustedResumeRegistry::default();
        let first = bind_trusted_connection(&sdk, options).unwrap();
        let key = first.resume_credential.clone();
        detach_trusted_connection(&registry, first).await;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let second = resume_trusted_connection(&sdk, &registry, &key)
            .await
            .unwrap();
        assert_ne!(key, second.resume_credential);
        tokio::time::sleep(std::time::Duration::from_millis(550)).await;
        let result = second
            .session
            .call_tool("list_windows".into(), "{}".into())
            .await
            .unwrap();
        assert_eq!(result.error_code.as_deref(), Some("permission_denied"));
        let key = second.resume_credential.clone();
        detach_trusted_connection(&registry, second).await;
        assert_eq!(
            resume_trusted_connection(&sdk, &registry, &key)
                .await
                .err()
                .as_deref(),
            Some("trusted session resume credential expired")
        );
        driver.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn trusted_session_call_waits_for_the_permission_gate() {
        let _guard = crate::test_runtime_lock().lock().await;
        let (driver, sdk, calls) = crate::probe_sdk().await;
        let options = cua_driver_sdk::TrustedSessionOptions {
            public_session: "pending-trusted".into(),
            policy: None,
        };
        // The `trusted_session_call` arm calls this bound session directly.
        let connection = bind_trusted_connection(&sdk, options).expect("bind trusted session");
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
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio::sync::Mutex;

    fn record(expires_at: Instant, transport_session: &str) -> TrustedResumeRecord {
        TrustedResumeRecord {
            request: super::DelegatedSessionRequest {
                public_session: "public-test".into(),
                policy: cua_driver_core::Policy::allow_all(),
                transport_session: transport_session.into(),
            },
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
        assert_eq!(live.request.transport_session, "live-lease");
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
        let (default_service, _) = Service::new(Arc::clone(&sdk));
        assert!(default_service.display_frame_root.is_none());
        let without = daemon_metadata_response(&sdk, false);
        assert!(without.ok);
        let without = without.result.unwrap();
        assert!(without.get("display_frame_handoff").is_none());
        assert!(without.get("display_frame_info_version").is_none());

        let (custom_service, _) = Service::new(Arc::clone(&sdk));
        let custom_service =
            custom_service.with_display_frame_root(Some(PathBuf::from("/var/tmp/sockdir")));
        assert!(custom_service.display_frame_root.is_some());
        let with = daemon_metadata_response(&sdk, true);
        assert!(with.ok);
        let with = with.result.unwrap();
        assert_eq!(with["display_frame_handoff"], true);
        assert_eq!(with["display_frame_info_version"], 1);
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
}

#[cfg(test)]
mod service_authorization_status_tests {
    use super::service_authorization_status;

    #[test]
    fn only_an_embedded_authenticated_service_reports_binding_ready() {
        let permissions = cua_driver_core::driver::Permissions::default();
        for trusted in [false, true] {
            let mut status = serde_json::json!({});
            service_authorization_status(&permissions.local, trusted, &mut status);
            assert_eq!(status["trusted_session_binding"], trusted);
            assert_eq!(status["active_grants"], serde_json::json!([]));
        }
    }
}

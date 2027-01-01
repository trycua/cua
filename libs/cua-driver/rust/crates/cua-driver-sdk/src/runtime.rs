// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Private platform-runtime composition behind the public SDK boundary.
//!
//! This is deliberately not a second public interface. Both imported SDK
//! objects and the daemon host construct the same runtime here; transport
//! adapters are downstream consumers of `CuaDriver`. The runtime itself is
//! core's [`Wire`]; this module builds the platform registry it
//! serves and reports its calls to the host's activity observer.

use crate::{DriverActivityEvent, DriverActivityKind, DriverActivityObserver};
/// Bound calls share the daemon's startup gate with ordinary calls.
pub(crate) struct RuntimeSession {
    runtime: Arc<DriverRuntime>,
    session: cua_driver_core::wire::BoundSession,
}
impl RuntimeSession {
    pub(crate) async fn invoke(&self, name: &str, args: Value) -> Option<ToolResult> {
        if !self.runtime.is_running() {
            return None;
        }
        if let Some(refusal) = self.runtime.permissions_pending_refusal() {
            return Some(refusal);
        }
        self.runtime.surface.ensure_idle_sweep();
        self.session.invoke(name, args).await
    }
}
use cua_driver_core::{
    protocol::ToolResult,
    restrictions::{self, PermissionMode, Restrictions},
    wire::{DelegatedSessionRequest, SessionAuthorizationError, SessionModeCeiling, Wire},
};
use cursor_overlay::CursorConfig;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::runtime::{Handle, RuntimeFlavor};

#[cfg(test)]
// A tokio mutex: the async tests hold it across awaits to serialize runtime
// ownership, and it does not poison the remaining tests when one fails.
pub(crate) static TEST_RUNTIME_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum RuntimeCreateError {
    #[allow(dead_code)]
    #[error(
        "runtime_already_exists: one direct Cua Driver runtime is already active in this process"
    )]
    AlreadyExists,
    #[error("invalid runtime authorization configuration: {0}")]
    Authorization(String),
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    #[error("runtime_unavailable: {0}")]
    Unavailable(String),
}

#[derive(Clone)]
pub(crate) struct RuntimeOptions {
    pub cursor: CursorConfig,
    pub restrictions: Option<Arc<Restrictions>>,
    /// Whether the importing/embedding host owns the runtime (so macOS
    /// permission checks stay status-only without Cua-owned prompts, and
    /// Windows `check_permissions.source` attributes the reply to `host`
    /// rather than the standalone `cua-driver serve` daemon).
    pub host_owns_permission_ux: bool,
    pub host_bundle_id: Option<String>,
    #[cfg_attr(
        not(all(target_os = "linux", not(target_env = "musl"))),
        allow(dead_code)
    )]
    pub prepare_desktop_environment: bool,
    pub register_host_tools: Option<fn(&mut Wire)>,
    pub authorization_ceiling: Option<SessionModeCeiling>,
    pub compatibility_authorization: Option<(PermissionMode, Option<Arc<Restrictions>>)>,
    /// Constructor-only authorization host. This object is never reachable from
    /// public tool arguments or transport metadata.
    pub authorization_host: Option<Arc<dyn cua_driver_core::wire::ProtectedConsentProvider>>,
    pub activity_observer: Option<Arc<dyn DriverActivityObserver>>,
}

impl RuntimeOptions {
    pub(crate) fn embedded() -> Self {
        Self {
            restrictions: None,
            cursor: CursorConfig {
                enabled: false,
                ..CursorConfig::default()
            },
            host_owns_permission_ux: true,
            host_bundle_id: None,
            prepare_desktop_environment: true,
            register_host_tools: None,
            authorization_ceiling: None,
            compatibility_authorization: None,
            authorization_host: None,
            activity_observer: None,
        }
    }

    pub(crate) fn embedded_with_ceiling(
        authorization_ceiling: SessionModeCeiling,
        compatibility_permission_mode: PermissionMode,
        compatibility_manifest: Option<Arc<Restrictions>>,
    ) -> Self {
        Self {
            authorization_ceiling: Some(authorization_ceiling),
            compatibility_authorization: Some((
                compatibility_permission_mode,
                compatibility_manifest,
            )),
            ..Self::embedded()
        }
    }
}

/// A platform's [`Wire`] under the authorization its host chose.
pub(crate) struct DriverRuntime {
    surface: Arc<Wire>,
    observer: Option<Arc<dyn DriverActivityObserver>>,
    pending: AtomicBool,
}

impl std::ops::Deref for DriverRuntime {
    type Target = Arc<Wire>;

    fn deref(&self) -> &Self::Target {
        &self.surface
    }
}

impl DriverRuntime {
    pub(crate) fn create(options: RuntimeOptions) -> Result<Arc<Self>, RuntimeCreateError> {
        #[cfg(target_os = "windows")]
        if let Err(reason) = platform_windows::diagnostics::interactive_desktop_check() {
            let hint = if reason.contains("Session 0") {
                ". Start `cua-driver serve` in your signed-in Windows desktop session so `cua-driver mcp` over SSH can proxy to it automatically"
            } else {
                ""
            };
            return Err(RuntimeCreateError::Unavailable(format!(
                "Cua Driver requires an interactive Windows user session: {reason}{hint}"
            )));
        }

        let mut wire = cua_driver_core::wire::with_runtime_scope(
            uuid::Uuid::new_v4().simple().to_string(),
            || build_registry(&options),
        );
        let (mode, manifest) = match options.compatibility_authorization {
            Some(v) => v,
            None => (
                restrictions::configured_permission_mode()
                    .map_err(RuntimeCreateError::Authorization)?,
                None,
            ),
        };
        if let Some(m) = manifest {
            m.validate_for_mode(mode)
                .map_err(RuntimeCreateError::Authorization)?;
            wire.narrow(&m)
        }
        if let Some(restrictions) = options.restrictions {
            wire.narrow(&restrictions);
        }
        wire.mode = mode;
        wire.ceiling = options.authorization_ceiling;
        let runtime = Arc::new(Self {
            surface: wire.shared(),
            observer: options.activity_observer,
            pending: AtomicBool::new(false),
        });
        Ok(runtime)
    }
    pub fn runtime_scope_key(&self) -> String {
        self.surface.runtime_scope_key().to_owned()
    }

    pub fn tools_list(&self) -> Result<Option<Value>, String> {
        self.is_running()
            .then(|| block_on_tools_list(&self.surface))
            .transpose()
    }
    pub fn create_trusted_session(
        self: &Arc<Self>,
        r: DelegatedSessionRequest,
    ) -> Result<Arc<RuntimeSession>, SessionAuthorizationError> {
        self.surface.create_trusted_session(r).map(|session| {
            Arc::new(RuntimeSession {
                session,
                runtime: self.clone(),
            })
        })
    }
    pub async fn shutdown(&self) {
        self.surface.drain().await
    }
    pub fn set_awaiting_permissions(&self, v: bool) {
        self.pending.store(v, Ordering::Release)
    }
    pub fn permissions_pending_refusal(&self) -> Option<ToolResult> {
        self.pending.load(Ordering::Acquire).then(||{
 let message="permissions_pending: macOS Accessibility or Screen Recording permission is still pending; no action started, retry after the permission gate completes";
 ToolResult::error(message).with_structured(serde_json::json!({"status":"refused","refusal":{"code":"permissions_pending","message":message}}))
 })
    }
    pub async fn invoke(&self, name: &str, args: Value) -> Option<ToolResult> {
        self.call(name, args, None, false).await
    }
    pub(crate) async fn call(
        &self,
        name: &str,
        args: Value,
        owner: Option<&str>,
        view: bool,
    ) -> Option<ToolResult> {
        if !self.is_running() {
            return None;
        }
        if let Some(refusal) = self.permissions_pending_refusal() {
            return Some(refusal);
        }
        self.surface.ensure_idle_sweep();
        let observed = self.observer.as_ref().map(|o| {
            let adapters = cua_driver_core::wire::enforcement_adapter_inventory_json();
            let ids = adapters
                .as_array()
                .unwrap()
                .iter()
                .filter(|a| {
                    a["operations"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|n| n == name)
                        || name == "browser_prepare"
                            && a["id"]
                                == if args["strategy"]["kind"] == "existing_profile" {
                                    "browser_prepare.existing_profile"
                                } else {
                                    "browser_prepare.isolated"
                                }
                })
                .filter_map(|a| a["id"].as_str().map(str::to_owned))
                .collect();
            (o, args["session"].as_str().map(str::to_owned), ids)
        });
        let result = if view {
            self.surface.invoke_browser_view(args, owner).await
        } else {
            self.surface.invoke_transport(name, args, owner).await
        };
        if let Some((observer, session, adapters)) = observed {
            report_activity(observer.as_ref(), name, session, adapters, &result)
        }
        Some(result)
    }
}
fn report_activity(
    observer: &dyn DriverActivityObserver,
    tool: &str,
    session: Option<String>,
    adapters: Vec<String>,
    result: &ToolResult,
) {
    let refusal_code = result
        .structured_content
        .as_ref()
        .and_then(|value| value.pointer("/refusal/code"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let success = result.is_error != Some(true);
    let event = |kind| DriverActivityEvent {
        kind,
        unix_ms: now_unix_ms(),
        tool_name: tool.to_owned(),
        adapter_ids: Vec::new(),
        risk_class: "r0".to_owned(),
        public_session: session.clone(),
        refusal_code: None,
    };
    let kind = if success {
        DriverActivityKind::AuthorizedAction
    } else if refusal_code.is_some() {
        DriverActivityKind::AuthorizationRefused
    } else {
        DriverActivityKind::ActionFailed
    };
    observer.on_activity(DriverActivityEvent {
        adapter_ids: adapters.clone(),
        risk_class: cua_driver_core::wire::risk_metadata_json(tool)["class"]
            .as_str()
            .unwrap()
            .to_owned(),
        refusal_code,
        ..event(kind)
    });
    if !success {
        return;
    }
    if tool == "start_session" {
        observer.on_activity(event(DriverActivityKind::SessionStarted));
    }
    if adapters
        .iter()
        .any(|id| id == "browser_prepare.existing_profile")
    {
        observer.on_activity(event(DriverActivityKind::GrantIssued));
    }
    if tool == "end_session" {
        observer.on_activity(event(DriverActivityKind::GrantRevoked));
        observer.on_activity(event(DriverActivityKind::SessionEnded));
    }
}
fn block_on_tools_list(registry: &Wire) -> Result<Value, String> {
    match Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            Ok(tokio::task::block_in_place(|| {
                handle.block_on(registry.tools_list_live())
            }))
        }
        Ok(_) => std::thread::scope(|scope| {
            std::thread::Builder::new()
                .name("cua-driver-tools-list".into())
                .spawn_scoped(scope, || tools_list_on_new_runtime(registry))
                .map_err(|error| format!("spawn tools_list helper thread: {error}"))?
                .join()
                .map_err(|_| "tools_list helper thread panicked".to_owned())?
        }),
        Err(_) => tools_list_on_new_runtime(registry),
    }
}

fn tools_list_on_new_runtime(registry: &Wire) -> Result<Value, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("create tools_list runtime: {error}"))?;
    Ok(runtime.block_on(registry.tools_list_live()))
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

/// Build the canonical SDK tool inventory without acquiring runtime ownership.
///
/// This metadata-only path cannot dispatch actions and therefore remains
/// available when the host has no interactive desktop (for example Windows
/// Session 0). Finite CLI inspection commands use it to preserve their
/// desktop-free compatibility contract without weakening runtime admission.
pub(crate) fn tool_inventory(options: RuntimeOptions) -> Value {
    build_registry(&options).tools_list()
}

fn build_registry(options: &RuntimeOptions) -> Wire {
    #[cfg(target_os = "macos")]
    let mut registry = {
        platform_macos::register_tools_with_cursor_and_provider(
            options.authorization_host.clone(),
            options.cursor.clone(),
            options.host_owns_permission_ux,
            options.host_bundle_id.clone(),
        )
    };

    #[cfg(target_os = "windows")]
    let mut registry = {
        platform_windows::register_tools_with_cursor_and_provider(
            options.authorization_host.clone(),
            options.cursor.clone(),
            options.host_owns_permission_ux,
            options.host_bundle_id.clone(),
        )
    };

    #[cfg(all(target_os = "linux", not(target_env = "musl")))]
    let mut registry = {
        configure_linux_runtime(options.prepare_desktop_environment);
        platform_linux::register_tools_with_cursor_and_provider(
            options.authorization_host.clone(),
            options.cursor.clone(),
        )
    };

    #[cfg(not(any(
        target_os = "macos",
        target_os = "windows",
        all(target_os = "linux", not(target_env = "musl"))
    )))]
    let mut registry = {
        let _ = options;
        Wire::new()
    };

    if let Some(register_host_tools) = options.register_host_tools {
        register_host_tools(&mut registry);
    }
    if !registry.is_known_tool("parse_visual_regions") {
        registry.register_perception_tool(crate::configured_perception_client());
    }
    registry
}

#[cfg(all(target_os = "linux", not(target_env = "musl")))]
fn configure_linux_runtime(prepare_desktop_environment: bool) {
    if prepare_desktop_environment {
        platform_linux::xauth::ensure_xauthority_discovered();
        platform_linux::session_bus::ensure_session_bus_discovered();
        if std::env::var_os("NO_AT_BRIDGE").as_deref() != Some(std::ffi::OsStr::new("1")) {
            platform_linux::a11y::ensure_chromium_accessibility_enabled();
            if let Err(error) = platform_linux::atspi::ensure_listener_active() {
                tracing::warn!("could not activate the persistent AT-SPI listener: {error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use cua_driver_core::wire::{
        ConsentAction, ConsentRequest, ProtectedConsentProvider, ProviderDecision,
    };
    use std::sync::Mutex;
    use std::time::Duration;

    struct TestProtectedHost;

    #[async_trait]
    impl ProtectedConsentProvider for TestProtectedHost {
        fn provider_id(&self) -> &'static str {
            "test.runtime-protected-host"
        }

        async fn request_consent(
            &self,
            request: &ConsentRequest,
        ) -> Result<ProviderDecision, String> {
            Ok(ProviderDecision {
                action: ConsentAction::Accept,
                request_digest: request.request_digest.clone(),
            })
        }
    }

    fn standard_options() -> RuntimeOptions {
        let ceiling = SessionModeCeiling::for_trusted_sessions(
            [PermissionMode::Standard],
            false,
            Duration::from_secs(60),
            Duration::from_secs(30),
        )
        .unwrap();
        let mut options =
            RuntimeOptions::embedded_with_ceiling(ceiling, PermissionMode::Standard, None);
        options.authorization_host = Some(Arc::new(TestProtectedHost));
        options
    }

    #[test]
    fn every_registered_tool_schema_matches_the_dispatch_argument_check() {
        let registry = build_registry(&RuntimeOptions::embedded());
        // These schemas declare `additionalProperties: true`.
        let open = [
            "browser_prepare",
            "start_session",
            "get_session",
            "list_sessions",
            "end_session",
        ];
        let violations = registry.input_conformance_violations(&open);
        assert!(violations.is_empty(), "{violations:#?}");
    }

    #[test]
    fn canonical_inventory_advertises_unavailable_perception_tool() {
        let inventory = tool_inventory(RuntimeOptions::embedded());
        let tools = inventory["tools"].as_array().unwrap();
        #[cfg(target_os = "macos")]
        {
            let names: std::collections::BTreeSet<_> = tools
                .iter()
                .map(|tool| tool["name"].as_str().unwrap())
                .collect();
            assert_eq!(names.len(), 41, "{names:?}");
            assert!(names.contains("browser_window_tabs") && names.contains("select_browser_tab"));
            assert!(names.contains("active_context") && names.contains("screen_lock"));
            assert_eq!(tools.len(), names.len());
        }
        assert_eq!(
            tools
                .iter()
                .filter(|tool| tool["name"] == "parse_visual_regions")
                .count(),
            1
        );
    }

    #[test]
    fn host_perception_registration_is_not_duplicated_in_inventory() {
        fn register(registry: &mut Wire) {
            registry.register_perception_tool(
                cua_driver_core::perception_client::PerceptionClient::unavailable(),
            );
        }
        let mut options = RuntimeOptions::embedded();
        options.register_host_tools = Some(register);
        let inventory = tool_inventory(options);
        assert_eq!(
            inventory["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|tool| tool["name"] == "parse_visual_regions")
                .count(),
            1
        );
    }

    #[test]
    fn tools_list_runs_cleanly_outside_and_inside_tokio_runtimes() {
        let _runtime_test = TEST_RUNTIME_LOCK.blocking_lock();
        let runtime = std::thread::spawn(|| DriverRuntime::create(standard_options()).unwrap())
            .join()
            .unwrap();
        assert!(runtime.tools_list().unwrap().is_some());

        let current = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        current.block_on(async {
            assert!(runtime.tools_list().unwrap().is_some());
            let cloned = runtime.clone();
            assert!(tokio::task::spawn_blocking(move || cloned.tools_list())
                .await
                .unwrap()
                .unwrap()
                .is_some());
        });

        let multi = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        multi.block_on(async {
            assert!(runtime.tools_list().unwrap().is_some());
            let cloned = runtime.clone();
            assert!(tokio::task::spawn_blocking(move || cloned.tools_list())
                .await
                .unwrap()
                .unwrap()
                .is_some());
            runtime.shutdown().await;
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn embedded_list_tools_json_does_not_block_async_worker() {
        use cua_driver_core::perception_client::{
            PerceptionClient, PerceptionClientHandle, PerceptionClientResolver,
        };
        use std::sync::mpsc;

        struct Gate {
            entered: mpsc::Sender<()>,
            release: Mutex<mpsc::Receiver<()>>,
        }

        static GATE: Mutex<Option<Arc<Gate>>> = Mutex::new(None);

        struct BlockingResolver;

        impl PerceptionClientResolver for BlockingResolver {
            fn fingerprint(&self) -> String {
                "blocking".to_owned()
            }

            fn resolve(&self) -> PerceptionClient {
                if let Some(gate) = GATE.lock().unwrap().clone() {
                    let _ = gate.entered.send(());
                    let _ = gate
                        .release
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(10));
                }
                PerceptionClient::unavailable()
            }
        }

        fn register_blocking_perception(registry: &mut Wire) {
            registry
                .register_perception_tool(PerceptionClientHandle::live(Arc::new(BlockingResolver)));
        }

        let _runtime_test = TEST_RUNTIME_LOCK.lock().await;
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *GATE.lock().unwrap() = Some(Arc::new(Gate {
            entered: entered_tx,
            release: Mutex::new(release_rx),
        }));

        let driver = crate::CuaDriver::create_for_host(crate::DriverHostOptions {
            cursor: cursor_overlay::CursorConfig {
                enabled: false,
                ..cursor_overlay::CursorConfig::default()
            },
            host_owns_permission_ux: false,
            host_bundle_id: None,
            prepare_desktop_environment: false,
            register_host_tools: Some(register_blocking_perception),
            authorization_host: None,
            activity_observer: None,
        });
        let list_driver = driver.clone();
        let listing = tokio::spawn(async move { list_driver.list_tools_json().await });

        // Wait on the single current-thread worker until the resolver blocks on
        // a background thread; if list_tools_json blocked this worker, the task
        // below would never make progress and we would deadlock/time out.
        tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(5)))
            .await
            .unwrap()
            .expect("blocking perception resolver started");

        let heartbeat = tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            42
        });
        assert_eq!(heartbeat.await.unwrap(), 42);
        assert!(!listing.is_finished());

        release_tx.send(()).unwrap();
        let listed = listing.await.unwrap().expect("list_tools_json succeeds");
        assert!(listed.contains("Not available now:"));

        *GATE.lock().unwrap() = None;
        driver.shutdown().await.unwrap();
    }
}

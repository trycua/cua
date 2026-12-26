// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Private platform-runtime composition behind the public SDK boundary.
//!
//! This is deliberately not a second public interface. Both imported SDK
//! objects and the daemon host construct the same runtime here; transport
//! adapters are downstream consumers of `CuaDriver`. The runtime itself is
//! core's [`DriverSurface`]; this module builds the platform registry it
//! serves and reports its calls to the host's activity observer.

use crate::{DriverActivityEvent, DriverActivityKind, DriverActivityObserver};
pub(crate) use cua_driver_core::driver_surface::SurfaceSession as RuntimeSession;
use cua_driver_core::{
    authorization::{PermissionMode, RiskClass},
    driver_surface::{CallReport, DriverSurface},
    session_authorization::{SessionAuthorizationRegistry, SessionModeCeiling},
    session_manifest::SessionManifest,
    tool::ToolRegistry,
};
use cursor_overlay::CursorConfig;
use serde_json::Value;
use std::sync::Arc;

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
    pub register_host_tools: Option<fn(&mut ToolRegistry)>,
    pub authorization_ceiling: Option<SessionModeCeiling>,
    pub compatibility_authorization: Option<(PermissionMode, Option<Arc<SessionManifest>>)>,
    /// Constructor-only authorization host. This object is never reachable from
    /// public tool arguments or transport metadata.
    pub authorization_host: Option<Arc<dyn cua_driver_core::consent::ProtectedConsentProvider>>,
    pub activity_observer: Option<Arc<dyn DriverActivityObserver>>,
}

impl RuntimeOptions {
    pub(crate) fn embedded() -> Self {
        Self {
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
        compatibility_manifest: Option<Arc<SessionManifest>>,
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

/// A platform's [`DriverSurface`] under the authorization its host chose.
pub(crate) struct DriverRuntime {
    surface: Arc<DriverSurface>,
    scope_key: String,
}

impl std::ops::Deref for DriverRuntime {
    type Target = Arc<DriverSurface>;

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
        let authorization_registry = Arc::new(match options.authorization_ceiling.clone() {
            Some(ceiling) => SessionAuthorizationRegistry::with_ceiling(ceiling),
            None => SessionAuthorizationRegistry::process()
                .map_err(RuntimeCreateError::Authorization)?,
        });
        let compatibility_context = match options.compatibility_authorization.clone() {
            Some((mode, manifest)) => authorization_registry
                .compatibility_context(mode, manifest)
                .map_err(RuntimeCreateError::Authorization)?,
            None => authorization_registry
                .legacy_context()
                .map_err(RuntimeCreateError::Authorization)?,
        };
        let scope_key = compatibility_context.runtime_scope_key();
        let observer = options.activity_observer.clone().map(|observer| {
            Box::new(move |report: &CallReport<'_>| report_activity(observer.as_ref(), report))
                as Box<cua_driver_core::driver_surface::CallObserver>
        });
        let surface = DriverSurface::open(
            authorization_registry,
            compatibility_context,
            observer,
            || build_registry(&options),
        );
        Ok(Arc::new(Self { surface, scope_key }))
    }

    pub(crate) fn runtime_scope_key(&self) -> String {
        self.scope_key.clone()
    }
}

fn report_activity(observer: &dyn DriverActivityObserver, report: &CallReport<'_>) {
    let refusal_code = report
        .result
        .structured_content
        .as_ref()
        .and_then(|value| value.pointer("/refusal/code"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let success = report.result.is_error != Some(true);
    let event = |kind| DriverActivityEvent {
        kind,
        unix_ms: now_unix_ms(),
        tool_name: report.tool.to_owned(),
        adapter_ids: Vec::new(),
        risk_class: RiskClass::R0.as_str().to_owned(),
        public_session: report.session.clone(),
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
        adapter_ids: report.adapters.iter().map(|id| id.to_string()).collect(),
        risk_class: report.risk.as_str().to_owned(),
        refusal_code,
        ..event(kind)
    });
    if !success {
        return;
    }
    if report.tool == "start_session" {
        observer.on_activity(event(DriverActivityKind::SessionStarted));
    }
    if report
        .adapters
        .contains(&"browser_prepare.existing_profile")
    {
        observer.on_activity(event(DriverActivityKind::GrantIssued));
    }
    if report.tool == "end_session" {
        observer.on_activity(event(DriverActivityKind::GrantRevoked));
        observer.on_activity(event(DriverActivityKind::SessionEnded));
    }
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

fn build_registry(options: &RuntimeOptions) -> ToolRegistry {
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
        ToolRegistry::new()
    };

    if let Some(register_host_tools) = options.register_host_tools {
        register_host_tools(&mut registry);
    }
    let perception_registered = registry.tools_list()["tools"]
        .as_array()
        .is_some_and(|tools| {
            tools.iter().any(|tool| {
                tool.get("name").and_then(Value::as_str) == Some("parse_visual_regions")
            })
        });
    if !perception_registered {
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
    use cua_driver_core::consent::{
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
        fn register(registry: &mut ToolRegistry) {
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
            PerceptionClient, PerceptionClientHandle, PerceptionClientResolver, ResolutionDeferred,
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

            fn resolve(&self) -> Result<PerceptionClient, ResolutionDeferred> {
                if let Some(gate) = GATE.lock().unwrap().clone() {
                    let _ = gate.entered.send(());
                    let _ = gate
                        .release
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(10));
                }
                Ok(PerceptionClient::unavailable())
            }
        }

        fn register_blocking_perception(registry: &mut ToolRegistry) {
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

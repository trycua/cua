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
    wire::{TrustedSessionError, TrustedSessionRequest, Wire},
    HostPolicy, HostPolicyHook,
};
use cursor_overlay::CursorConfig;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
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
    #[error("invalid host policy: {0}")]
    Policy(String),
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    #[error("runtime_unavailable: {0}")]
    Unavailable(String),
}

#[derive(Clone)]
pub(crate) struct RuntimeOptions {
    pub cursor: CursorConfig,
    /// Limits of this runtime, on top of the ones the process started with.
    pub policy: HostPolicy,
    /// Whether the importing/embedding host owns the runtime (so macOS
    /// permission checks stay status-only without Cua-owned prompts, and
    /// Windows `check_permissions.source` attributes the reply to `host`
    /// rather than the standalone `cua-driver serve` daemon).
    // Linux has no permission prompts to attribute.
    #[cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]
    pub host_owns_permission_ux: bool,
    #[cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]
    pub host_bundle_id: Option<String>,
    #[cfg_attr(
        not(all(target_os = "linux", not(target_env = "musl"))),
        allow(dead_code)
    )]
    pub prepare_desktop_environment: bool,
    pub register_host_tools: Option<fn(&mut Wire)>,
    /// Constructor-only. Never reachable from tool arguments or transport
    /// metadata.
    pub policy_hook: Option<Arc<dyn HostPolicyHook>>,
    pub activity_observer: Option<Arc<dyn DriverActivityObserver>>,
}

impl RuntimeOptions {
    pub(crate) fn embedded() -> Self {
        Self {
            policy: HostPolicy::default(),
            cursor: CursorConfig {
                enabled: false,
                ..CursorConfig::default()
            },
            host_owns_permission_ux: true,
            host_bundle_id: None,
            prepare_desktop_environment: true,
            register_host_tools: None,
            policy_hook: None,
            activity_observer: None,
        }
    }
}

/// A platform's [`Wire`] under the policy its host chose.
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

        HostPolicy::configured().map_err(RuntimeCreateError::Policy)?;
        let mut wire = cua_driver_core::wire::with_runtime_scope(
            uuid::Uuid::new_v4().simple().to_string(),
            || build_registry(&options),
        );
        wire.narrow(&options.policy);
        let prompts = wire
            .policy()
            .automation_default(options.host_owns_permission_ux);
        wire.narrow(&prompts);
        if let Some(hook) = options.policy_hook {
            wire.set_policy_hook(hook)
                .map_err(RuntimeCreateError::Policy)?;
        }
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

    pub fn tools_list(&self) -> Option<Value> {
        self.is_running().then(|| self.surface.tools_list())
    }
    pub fn create_trusted_session(
        self: &Arc<Self>,
        r: TrustedSessionRequest,
    ) -> Result<Arc<RuntimeSession>, TrustedSessionError> {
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
        let observed = self
            .observer
            .as_ref()
            .map(|o| (o, args["session"].as_str().map(str::to_owned)));
        let result = if view {
            self.surface.invoke_browser_view(args, owner).await
        } else {
            self.surface.invoke_transport(name, args, owner).await
        };
        if let Some((observer, session)) = observed {
            report_activity(observer.as_ref(), name, session, &result)
        }
        Some(result)
    }
}
fn report_activity(
    observer: &dyn DriverActivityObserver,
    tool: &str,
    session: Option<String>,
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
        public_session: session.clone(),
        refusal_code: None,
    };
    let kind = if success {
        DriverActivityKind::ActionSucceeded
    } else if refusal_code.is_some() {
        DriverActivityKind::ActionRefused
    } else {
        DriverActivityKind::ActionFailed
    };
    observer.on_activity(DriverActivityEvent {
        refusal_code,
        ..event(kind)
    });
    if success && tool == "start_session" {
        observer.on_activity(event(DriverActivityKind::SessionStarted));
    }
    if success && tool == "end_session" {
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

fn build_registry(options: &RuntimeOptions) -> Wire {
    #[cfg(target_os = "macos")]
    let mut registry = {
        platform_macos::register_tools_with_cursor(
            options.cursor.clone(),
            options.host_owns_permission_ux,
            options.host_bundle_id.clone(),
        )
    };

    #[cfg(target_os = "windows")]
    let mut registry = {
        platform_windows::register_tools_for_host(
            options.cursor.clone(),
            options.host_owns_permission_ux,
            options.host_bundle_id.clone(),
        )
    };

    #[cfg(all(target_os = "linux", not(target_env = "musl")))]
    let mut registry = {
        configure_linux_runtime(options.prepare_desktop_environment);
        platform_linux::register_tools_with_cursor(options.cursor.clone())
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
    fn the_inventory_lists_each_primitive_once_and_no_visual_parser() {
        let inventory = tool_inventory(RuntimeOptions::embedded());
        let tools = inventory["tools"].as_array().unwrap();
        let names: std::collections::BTreeSet<_> = tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(tools.len(), names.len());
        assert!(!names.contains("parse_visual_regions"));
        #[cfg(target_os = "macos")]
        assert!(names.contains("browser_window_tabs") && names.contains("agent_display"));
    }

    #[test]
    fn a_runtime_keeps_the_limits_it_was_created_with() {
        let _runtime_test = TEST_RUNTIME_LOCK.blocking_lock();
        let mut options = RuntimeOptions::embedded();
        options.policy = HostPolicy::parse("disabled_tools: [kill_app]").unwrap();
        let runtime = DriverRuntime::create(options).unwrap();
        let tools = runtime.tools_list().unwrap();
        let listed = tools["tools"].as_array().unwrap();
        assert!(!listed.is_empty());
        assert!(listed.iter().all(|tool| tool["name"] != "kill_app"));
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(runtime.shutdown());
        assert!(runtime.tools_list().is_none());
    }
}

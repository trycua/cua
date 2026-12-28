// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A driver as its host holds it: a tool registry, the admission gate in front
//! of it, the drain that closes it, and the sweep that ends what its callers
//! abandoned.
//!
//! The platform crates depend on this one, so the host builds the registry and
//! hands it in. [`DriverSurface::open`] gives a runtime its own authorization
//! scope, whose sessions, snapshots and recording end with the surface.
//! [`DriverSurface::for_process`] serves a registry other code in the process
//! also dispatches to, under the process's authorization; that scope outlives
//! the surface, which only gates, drains and sweeps.

use crate::authorization::RiskClass;
use crate::protocol::ToolResult;
use crate::recording::StopBy;
use crate::session::{self, DEFAULT_SESSION_IDLE_TTL};
use crate::session_authorization::{
    DelegatedSessionRequest, EffectiveAuthorizationContext, SessionAuthorizationError,
    SessionAuthorizationRegistry,
};
use crate::tool::{process_context, with_runtime_scope, ToolRegistry, TrustedInvocationEvidence};
use serde_json::Value;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;
use tokio::runtime::{Handle, RuntimeFlavor};

const RECORDING_IDLE_TTL: Duration = Duration::from_secs(300);
const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(30);
const PERMISSIONS_PENDING: &str = "permissions_pending: macOS Accessibility or Screen Recording permission is still pending; no action started, retry after the permission gate completes";

/// Whether the surface accepts tool calls. `Closed` is terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Admission {
    Open = 0,
    /// The host's permission gate has not confirmed its grants yet. Inventory
    /// and lifecycle diagnostics stay reachable; no tool runs.
    AwaitingPermissions = 1,
    Closed = 2,
}

impl Admission {
    fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Open,
            1 => Self::AwaitingPermissions,
            _ => Self::Closed,
        }
    }
}

/// A finished call, as reported to a host that watches its runtime.
pub struct CallReport<'a> {
    pub tool: &'a str,
    pub session: Option<String>,
    pub risk: RiskClass,
    pub adapters: Vec<&'static str>,
    pub result: &'a ToolResult,
}

pub type CallObserver = dyn Fn(&CallReport<'_>) + Send + Sync;

/// The authorization scope one runtime owns.
struct Generation {
    authorization: Arc<SessionAuthorizationRegistry>,
    context: Arc<EffectiveAuthorizationContext>,
}

impl Generation {
    /// Ends everything the scope still holds. Dropping the surface may happen
    /// outside a Tokio runtime, so session-end hooks run inside `handle`.
    fn retire(&self, handle: Option<Handle>) {
        self.authorization.revoke_all();
        let scope = self.context.runtime_scope_key();
        let prefix = self.context.runtime_scope().prefix();
        {
            let _entered = handle.as_ref().map(Handle::enter);
            session::revoke_sessions_with_prefix(prefix);
        }
        session::forget_ended_sessions_with_prefix(prefix);
        session::forget_suspended_runtime_scope(&scope);
        crate::observations::retire_runtime_scope(&scope);
    }
}

struct Maintenance {
    stop: mpsc::Sender<()>,
    thread: std::thread::JoinHandle<()>,
}

pub struct DriverSurface {
    registry: Arc<ToolRegistry>,
    /// `None` when the surface shares the process's authorization.
    generation: Option<Generation>,
    admission: AtomicU8,
    last_activity: AtomicU64,
    /// Calls hold a read guard; shutdown takes the write guard after closing
    /// admission. Therefore shutdown is idempotent and does not return while a
    /// previously admitted operation is still executing.
    in_flight: tokio::sync::RwLock<()>,
    maintenance: Mutex<Option<Maintenance>>,
    /// Tokio runtime handle entered by the maintenance thread (and a drop
    /// outside a runtime) so session-end hooks can spawn async cleanups via
    /// `Handle::try_current()` without eagerly starting an executor at
    /// construction time.
    tokio_handle: Mutex<Option<Handle>>,
    observer: Option<Box<CallObserver>>,
}

impl DriverSurface {
    /// Open the surface of one runtime, which owns `authorization`'s scope.
    /// `build` runs inside that scope, so what the registry caches is keyed to
    /// the runtime that will look it up.
    pub fn open(
        authorization: Arc<SessionAuthorizationRegistry>,
        context: Arc<EffectiveAuthorizationContext>,
        observer: Option<Box<CallObserver>>,
        build: impl FnOnce() -> ToolRegistry,
    ) -> Arc<Self> {
        let registry = with_runtime_scope(context.runtime_scope_key(), || {
            let mut registry = build();
            stop_recording_with_its_session(&mut registry);
            registry
        });
        let generation = Generation {
            authorization,
            context,
        };
        Self::start(registry, Some(generation), observer)
    }

    /// Open a surface over the process's own authorization. Calls that reach
    /// the registry directly share its sessions, so dropping the surface ends
    /// none of them.
    pub fn for_process<E>(build: impl FnOnce() -> Result<ToolRegistry, E>) -> Result<Arc<Self>, E> {
        let registry = match process_context() {
            Ok(context) => with_runtime_scope(context.runtime_scope_key(), build)?,
            // Every call will be refused with this configuration error.
            Err(_) => build()?,
        };
        Ok(Self::start(registry, None, None))
    }

    fn start(
        registry: ToolRegistry,
        generation: Option<Generation>,
        observer: Option<Box<CallObserver>>,
    ) -> Arc<Self> {
        let registry = Arc::new(registry);
        registry.init_self_weak();
        let surface = Arc::new(Self {
            registry,
            generation,
            admission: AtomicU8::new(Admission::Open as u8),
            last_activity: AtomicU64::new(now_unix_secs()),
            in_flight: tokio::sync::RwLock::new(()),
            maintenance: Mutex::new(None),
            tokio_handle: Mutex::new(Handle::try_current().ok()),
            observer,
        });
        surface.spawn_maintenance(
            MAINTENANCE_INTERVAL,
            configured_ttl(
                "CUA_DRIVER_RS_SESSION_IDLE_TTL_SECS",
                DEFAULT_SESSION_IDLE_TTL,
            ),
            configured_ttl("CUA_DRIVER_RS_RECORDING_IDLE_TTL_SECS", RECORDING_IDLE_TTL),
        );
        surface
    }

    pub fn registry(&self) -> &Arc<ToolRegistry> {
        &self.registry
    }

    fn admission(&self) -> Admission {
        Admission::from_u8(self.admission.load(Ordering::Acquire))
    }

    pub fn is_running(&self) -> bool {
        self.admission() != Admission::Closed
    }

    /// Hold or release tool calls for the host's permission gate. A closed
    /// surface stays closed.
    pub fn set_awaiting_permissions(&self, awaiting: bool) {
        let (from, to) = if awaiting {
            (Admission::Open, Admission::AwaitingPermissions)
        } else {
            (Admission::AwaitingPermissions, Admission::Open)
        };
        let _ = self.admission.compare_exchange(
            from as u8,
            to as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    /// The refusal every tool call gets while the permission gate is pending.
    /// It answers before any other refusal.
    pub fn permissions_pending_refusal(&self) -> Option<ToolResult> {
        (self.admission() == Admission::AwaitingPermissions)
            .then(|| refusal("permissions_pending", PERMISSIONS_PENDING))
    }

    /// Close admission, wait for the admitted calls, then end what this
    /// runtime owns.
    pub async fn shutdown(&self) {
        self.admission
            .store(Admission::Closed as u8, Ordering::Release);
        let _drained = self.in_flight.write().await;
        self.stop_maintenance();
        if let Some(generation) = &self.generation {
            generation.retire(None);
            let recording = self.registry.recording.clone();
            if recording.is_armed() {
                let _ = tokio::task::spawn_blocking(move || recording.stop(StopBy::Anyone)).await;
            }
            self.registry.run_runtime_cleanups();
        }
    }

    /// The live inventory, or `None` once closed. Callable from any thread,
    /// inside or outside a Tokio runtime.
    pub fn tools_list(&self) -> Result<Option<Value>, String> {
        if !self.is_running() {
            return Ok(None);
        }
        block_on_tools_list(&self.registry).map(Some)
    }

    pub fn is_known_tool(&self, name: &str) -> bool {
        self.is_running() && self.registry.is_known_tool(name)
    }

    /// Dispatch under this surface's own authorization. `None` once closed.
    pub async fn invoke(&self, name: &str, args: Value) -> Option<ToolResult> {
        self.dispatch(name, args, None, TrustedInvocationEvidence::default())
            .await
    }

    pub async fn invoke_from_trusted_adapter(
        &self,
        name: &str,
        mut args: Value,
    ) -> Option<ToolResult> {
        let evidence = TrustedInvocationEvidence::extract_from_adapter_args(&mut args);
        self.dispatch(name, args, None, evidence).await
    }

    pub async fn invoke_browser_view_from_trusted_adapter(
        &self,
        mut args: Value,
    ) -> Option<ToolResult> {
        let evidence = TrustedInvocationEvidence::extract_from_adapter_args(&mut args)
            .with_internal_browser_view();
        self.dispatch("browser_cdp", args, None, evidence).await
    }

    async fn dispatch(
        &self,
        name: &str,
        args: Value,
        bound: Option<Arc<EffectiveAuthorizationContext>>,
        evidence: TrustedInvocationEvidence,
    ) -> Option<ToolResult> {
        if let Some(refusal) = self.permissions_pending_refusal() {
            return Some(refusal);
        }
        if !self.is_running() {
            return None;
        }
        self.record_tokio_handle();
        self.last_activity.store(now_unix_secs(), Ordering::Relaxed);
        let _operation = self.in_flight.read().await;
        if !self.is_running() {
            return None;
        }
        let context = match (bound, &self.generation) {
            (Some(context), _) => context,
            (None, Some(generation)) => generation.context.clone(),
            (None, None) => match process_context() {
                Ok(context) => context,
                Err(refusal) => return Some(refusal),
            },
        };
        let session = args.get("session").and_then(Value::as_str);
        let ending = session
            .filter(|_| name == "end_session" && self.generation.is_some())
            .map(|session| context.runtime_session_key(session));
        let watched = self.observer.as_deref().map(|observer| {
            let adapters = crate::authorization::enforcement_adapters_for_call(name, &args);
            (
                observer,
                session.filter(|id| !id.is_empty()).map(str::to_owned),
                crate::authorization::classify_tool_call(name, &args),
                adapters.into_iter().map(|adapter| adapter.id).collect(),
            )
        });
        let result = self
            .registry
            .invoke_with_context_and_evidence(name, args, context, evidence)
            .await;
        if let Some((observer, session, risk, adapters)) = watched {
            observer(&CallReport {
                tool: name,
                session,
                risk,
                adapters,
                result: &result,
            });
        }
        if let Some(session) = ending {
            // `end_session` is a lifecycle boundary: do not report completion
            // until any recording owned by the session has finalized.
            let recording = self.registry.recording.clone();
            let _ =
                tokio::task::spawn_blocking(move || recording.stop(StopBy::Owner(&session))).await;
        }
        Some(result)
    }

    /// Bind a session to a context of its own. Only a runtime that owns its
    /// scope can delegate from it.
    pub fn create_trusted_session(
        self: &Arc<Self>,
        request: DelegatedSessionRequest,
    ) -> Result<Arc<SurfaceSession>, SessionAuthorizationError> {
        let generation = self
            .generation
            .as_ref()
            .filter(|_| self.is_running())
            .ok_or(SessionAuthorizationError::RuntimeUnavailable)?;
        Ok(Arc::new(SurfaceSession {
            context: generation.authorization.delegate(request)?,
            authorization: generation.authorization.clone(),
            surface: self.clone(),
        }))
    }

    fn record_tokio_handle(&self) {
        let Ok(current) = Handle::try_current() else {
            return;
        };
        let mut slot = self.tokio_handle.lock().unwrap();
        if slot
            .as_ref()
            .is_none_or(|stored| stored.id() != current.id())
        {
            *slot = Some(current);
        }
    }

    fn tokio_handle(&self) -> Option<Handle> {
        self.tokio_handle.lock().unwrap().clone()
    }

    fn spawn_maintenance(
        self: &Arc<Self>,
        every: Duration,
        session_ttl: Duration,
        recording_ttl: Duration,
    ) {
        let surface = Arc::downgrade(self);
        let (stop, stopped) = mpsc::channel();
        let thread = std::thread::spawn(move || loop {
            if stopped.recv_timeout(every).is_ok() {
                break;
            }
            let Some(surface) = surface.upgrade().filter(|surface| surface.is_running()) else {
                break;
            };
            surface.maintain(session_ttl, recording_ttl);
        });
        *self.maintenance.lock().unwrap() = Some(Maintenance { stop, thread });
    }

    fn stop_maintenance(&self) {
        if let Some(maintenance) = self.maintenance.lock().unwrap().take() {
            let _ = maintenance.stop.send(());
            if maintenance.thread.thread().id() != std::thread::current().id() {
                let _ = maintenance.thread.join();
            }
        }
    }

    /// End this surface's sessions idle past `ttl`, and return their ids. A
    /// process surface answers for every session in the process.
    pub fn end_idle_sessions(&self, ttl: Duration) -> Vec<String> {
        let prefix = self
            .generation
            .as_ref()
            .map(|generation| generation.context.runtime_scope().prefix())
            .unwrap_or_default();
        // Enter the Tokio handle only around eviction, so session-end hooks
        // that spawn async cleanup execute on idle timeout without blocking
        // this thread on the runtime (preventing shutdown deadlocks on
        // current-thread runtimes).
        let handle = self.tokio_handle();
        let _entered = handle.as_ref().map(Handle::enter);
        session::evict_idle_with_prefix(ttl, prefix)
    }

    fn maintain(&self, session_ttl: Duration, recording_ttl: Duration) {
        let ended = self.end_idle_sessions(session_ttl);
        if !ended.is_empty() {
            tracing::info!(count = ended.len(), "ended sessions idle past their TTL");
        }
        // A process surface does not see the calls that reach the registry
        // directly, so it cannot tell an idle recording from a busy one.
        let idle = now_unix_secs().saturating_sub(self.last_activity.load(Ordering::Relaxed));
        if self.generation.is_none() || idle < recording_ttl.as_secs() {
            return;
        }
        let recording = &self.registry.recording;
        if let Some(generation) = recording.current_state().generation {
            tracing::warn!(idle, "auto-stopping a recording idle past its TTL");
            let _ = recording.stop(StopBy::Generation(generation));
        }
    }
}

impl Drop for DriverSurface {
    fn drop(&mut self) {
        let was_running = self
            .admission
            .swap(Admission::Closed as u8, Ordering::AcqRel)
            != Admission::Closed as u8;
        self.stop_maintenance();
        let Some(generation) = &self.generation else {
            return;
        };
        let outside_runtime = Handle::try_current().is_err();
        generation.retire(self.tokio_handle().filter(|_| outside_runtime));
        // Explicit `shutdown()` drains work and finalizes recordings. Drop is
        // runtime-scoped and non-blocking so a retained binding cannot affect
        // another generation.
        if was_running {
            let _ = self.registry.recording.stop(StopBy::Anyone);
        }
    }
}

/// One host session bound to an immutable authorization context, revoked when
/// the session ends or the last holder drops it.
pub struct SurfaceSession {
    surface: Arc<DriverSurface>,
    authorization: Arc<SessionAuthorizationRegistry>,
    context: Arc<EffectiveAuthorizationContext>,
}

impl SurfaceSession {
    pub async fn invoke(&self, name: &str, mut args: Value) -> Option<ToolResult> {
        if let Some(refusal) = self.surface.permissions_pending_refusal() {
            return Some(refusal);
        }
        crate::tool_args::sanitize_reserved_args(&mut args);
        let Some(arguments) = args.as_object_mut() else {
            return Some(refusal(
                "permission_denied",
                "session-bound actions require an object argument",
            ));
        };
        let bound = self.context.public_session();
        if arguments
            .get("session")
            .and_then(Value::as_str)
            .is_some_and(|session| Some(session) != bound)
        {
            return Some(refusal(
                "permission_denied",
                "public session substitution does not match the bound authorization context",
            ));
        }
        arguments.insert("session".to_owned(), bound.into());
        let context = self.context.clone();
        let result = self
            .surface
            .dispatch(name, args, Some(context), Default::default())
            .await;
        if name == "end_session" && result.as_ref().is_some_and(|r| r.is_error != Some(true)) {
            self.authorization.revoke(&self.context);
        }
        result
    }
}

impl Drop for SurfaceSession {
    fn drop(&mut self) {
        self.authorization.revoke(&self.context);
    }
}

fn stop_recording_with_its_session(registry: &mut ToolRegistry) {
    let recording = Arc::downgrade(&registry.recording);
    let hook = session::register_scoped_fallible_session_end_hook("recording", move |session| {
        let Some(recording) = recording.upgrade() else {
            return Ok(());
        };
        recording
            .stop(StopBy::Owner(session))
            .map_err(|error| error.to_string())
    });
    registry.retain_hook(hook);
}

fn refusal(code: &str, message: &str) -> ToolResult {
    ToolResult::error(message).with_structured(serde_json::json!({
        "status": "refused",
        "refusal": {
            "code": code,
            "message": message,
        }
    }))
}

fn configured_ttl(name: &str, default: Duration) -> Duration {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .map_or(default, Duration::from_secs)
}

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn block_on_tools_list(registry: &ToolRegistry) -> Result<Value, String> {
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

fn tools_list_on_new_runtime(registry: &ToolRegistry) -> Result<Value, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("create tools_list runtime: {error}"))?;
    Ok(runtime.block_on(registry.tools_list_live()))
}

#[cfg(test)]
#[path = "driver_surface/tests.rs"]
mod tests;

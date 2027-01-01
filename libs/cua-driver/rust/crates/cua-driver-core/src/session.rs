// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Session metadata and resource cleanup for transport and host observers.
//! Only a Session owns its admission state. The index below cannot create
//! sessions or extend a session's lifetime.
use crate::wire::Bound;
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, Weak},
    time::Duration,
};
pub const DEFAULT_SESSION_IDLE_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCleanupFailure {
    pub hook: String,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCleanupReport {
    pub complete: bool,
    pub in_progress: bool,
    pub failures: Vec<SessionCleanupFailure>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEndReason {
    Explicit,
    IdleTimeout,
    ProcessExit,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionTransport {
    Cli,
    Daemon,
    McpStdio,
    McpHttp,
}

impl SessionTransport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Daemon => "daemon",
            Self::McpStdio => "mcp_stdio",
            Self::McpHttp => "mcp_http",
        }
    }
}

/// Closed entry-surface category for one explicit session episode. This is
/// deliberately independent from transport: Python and TypeScript SDKs both
/// use the direct daemon transport, while MCP can use stdio or HTTP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionClientKind {
    Cli,
    Direct,
    Mcp,
    PythonSdk,
    TypescriptSdk,
}

impl SessionClientKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Direct => "direct",
            Self::Mcp => "mcp",
            Self::PythonSdk => "python_sdk",
            Self::TypescriptSdk => "typescript_sdk",
        }
    }
}

pub fn infer_transport_metadata(owner: &str) -> (SessionTransport, SessionClientKind) {
    if owner.contains(":http-") {
        (SessionTransport::McpHttp, SessionClientKind::Mcp)
    } else if owner.contains(":mcp-") {
        (SessionTransport::McpStdio, SessionClientKind::Mcp)
    } else if owner.contains(":cli-") {
        (SessionTransport::Cli, SessionClientKind::Cli)
    } else {
        (SessionTransport::Daemon, SessionClientKind::Direct)
    }
}

type CursorVisibility = Arc<dyn Fn(&str) -> bool + Send + Sync>;
#[derive(Debug, Clone)]
pub struct LifecycleSessionSnapshot {
    pub runtime_id: String,
    pub public_label: Option<String>,
    pub implicit: bool,
    pub transport: SessionTransport,
    pub client_kind: SessionClientKind,
    pub owner_transport: String,
    pub ending: bool,
    pub started_for: Duration,
    pub idle: Duration,
    pub idle_ttl: Duration,
    pub expires_in: Duration,
}
/// The runtime generation and public label inside a runtime-private id.
fn split_runtime_id(session_id: &str) -> Option<(&str, &str)> {
    let (scope, label) = session_id.strip_prefix("__cua_runtime_")?.split_once(':')?;
    (scope.len() == 32 && scope.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then_some((scope, label))
}

pub(crate) fn public_session_label(session_id: &str) -> &str {
    split_runtime_id(session_id).map_or(session_id, |(_, label)| label)
}

type EndCallback = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;
#[derive(Clone)]
enum Hook {
    Cursor(CursorVisibility),
    End(String, EndCallback),
    Revive(Arc<dyn Fn(&str) + Send + Sync>),
}
static HOOKS: LazyLock<Mutex<Vec<Weak<Hook>>>> = LazyLock::new(Default::default);
pub struct HookRegistration {
    _hook: Arc<Hook>,
}
fn add(hook: Hook) -> HookRegistration {
    let hook = Arc::new(hook);
    let mut hooks = HOOKS.lock().unwrap();
    hooks.retain(|h| h.strong_count() > 0);
    hooks.push(Arc::downgrade(&hook));
    HookRegistration { _hook: hook }
}
fn hooks() -> Vec<Arc<Hook>> {
    HOOKS
        .lock()
        .unwrap()
        .iter()
        .filter_map(Weak::upgrade)
        .collect()
}
pub fn register_session_end_hook(hook: impl Fn(&str) + Send + Sync + 'static) {
    std::mem::forget(register_scoped_session_end_hook(hook));
}
pub fn register_scoped_session_end_hook(
    hook: impl Fn(&str) + Send + Sync + 'static,
) -> HookRegistration {
    register_scoped_fallible_session_end_hook("session_state", move |id| {
        hook(id);
        Ok(())
    })
}
pub fn register_scoped_fallible_session_end_hook(
    name: impl Into<String>,
    hook: impl Fn(&str) -> Result<(), String> + Send + Sync + 'static,
) -> HookRegistration {
    add(Hook::End(name.into(), Arc::new(hook)))
}
pub fn register_scoped_session_revive_hook(
    hook: impl Fn(&str) + Send + Sync + 'static,
) -> HookRegistration {
    add(Hook::Revive(Arc::new(hook)))
}
pub fn register_scoped_cursor_visibility(f: CursorVisibility) -> HookRegistration {
    add(Hook::Cursor(f))
}
pub fn cursor_visible(id: &str) -> bool {
    hooks()
        .iter()
        .any(|h| matches!(&**h,Hook::Cursor(f) if f(id)))
}
pub fn session_end_hook_count() -> usize {
    hooks()
        .iter()
        .filter(|h| matches!(&***h, Hook::End(..)))
        .count()
}
pub(crate) fn cleanup(id: &str) -> Vec<SessionCleanupFailure> {
    hooks()
        .iter()
        .filter_map(|h| match &**h {
            Hook::End(name, f) => f(id).err().map(|error| SessionCleanupFailure {
                hook: name.clone(),
                error,
            }),
            _ => None,
        })
        .collect()
}

type Index = HashMap<String, Weak<dyn Bound>>;
static LIVE: LazyLock<Mutex<Index>> = LazyLock::new(Default::default);
pub(crate) fn track(session: &Arc<dyn Bound>) {
    let id = &session.life().id;
    LIVE.lock()
        .unwrap()
        .insert(id.clone(), Arc::downgrade(session));
}
/// The last strong reference may be in Drop. Compare allocation identities
/// without upgrading a weak pointer or removing a replacement session.
pub(crate) fn untrack(session: &dyn Bound) {
    let mut index = LIVE.lock().unwrap();
    let id = &session.life().id;
    if index
        .get(id)
        .is_some_and(|entry| std::ptr::addr_eq(entry.as_ptr(), session))
    {
        index.remove(id);
        if index.is_empty() {
            *index = Index::new();
        }
    }
}
fn find(id: &str) -> Option<Arc<dyn Bound>> {
    LIVE.lock().unwrap().get(id)?.upgrade()
}
fn sessions(prefix: &str) -> Vec<Arc<dyn Bound>> {
    LIVE.lock()
        .unwrap()
        .iter()
        .filter(|(id, _)| id.starts_with(prefix))
        .filter_map(|(_, s)| s.upgrade())
        .collect()
}
pub fn session_snapshot(id: &str, owner: &str, ttl: Duration) -> Option<LifecycleSessionSnapshot> {
    find(id)
        .filter(|s| s.life().owner == owner)
        .and_then(|s| s.life().snapshot(ttl))
}
pub fn list_session_snapshots_with_prefix(
    prefix: &str,
    ttl: Duration,
) -> Vec<LifecycleSessionSnapshot> {
    let mut v: Vec<_> = sessions(prefix)
        .iter()
        .filter_map(|s| s.life().snapshot(ttl))
        .collect();
    v.sort_by(|a, b| a.runtime_id.cmp(&b.runtime_id));
    v
}
pub fn recording_active(id: &str) -> bool {
    find(id).is_some_and(|s| s.recording_active())
}
pub fn has_session_activity(id: &str) -> bool {
    find(id).is_some_and(|s| !s.life().finished())
}
fn termination_status(id: &str, live: impl FnOnce(&crate::driver::Life) -> bool) -> bool {
    if let Some(session) = find(id) {
        return live(session.life());
    }
    // Cleanup removes runtime IDs from the live index. Detached adapters
    // instead keep their own end marker until explicit revival.
    id.starts_with("__cua_runtime_") || detached().lock().unwrap().contains(id)
}
/// Cancellation stays visible from the moment admission closes through teardown.
pub fn is_session_ending(id: &str) -> bool {
    termination_status(id, crate::driver::Life::closed)
}
/// Cleanup is complete, including the release of all admitted worker leases.
pub fn is_session_ended(id: &str) -> bool {
    termination_status(id, crate::driver::Life::finished)
}
fn detached() -> &'static Mutex<std::collections::HashSet<String>> {
    static CLOSED: LazyLock<Mutex<std::collections::HashSet<String>>> =
        LazyLock::new(Default::default);
    &CLOSED
}
pub fn end_session(id: &str) -> bool {
    fire_session_end(id)
}
pub fn fire_session_end(id: &str) -> bool {
    if let Some(session) = find(id) {
        session.end(SessionEndReason::Explicit);
        return true;
    }
    if !detached().lock().unwrap().insert(id.to_string()) {
        return false;
    }
    cleanup(id);
    true
}
pub fn revive_session(id: &str) -> bool {
    let revived = detached().lock().unwrap().remove(id);
    for h in hooks() {
        if let Hook::Revive(f) = &*h {
            f(id)
        }
    }
    revived
}
pub fn end_sessions_for_owner(owner: &str, reason: SessionEndReason) -> usize {
    sessions("")
        .into_iter()
        .filter(|s| s.life().owner == owner)
        .inspect(|s| s.end(reason))
        .count()
}
pub fn end_trusted_adapter_transport(owner: &str) -> usize {
    sessions("")
        .into_iter()
        .filter(|s| {
            let private = &s.life().owner;
            private == owner
                || private
                    .strip_prefix("__cua_runtime_")
                    .and_then(|s| s.split_once(':'))
                    .is_some_and(|(_, raw)| raw == owner)
        })
        .inspect(|s| s.end(SessionEndReason::ProcessExit))
        .count()
}
pub fn revoke_sessions_with_prefix(prefix: &str) -> usize {
    sessions(prefix)
        .into_iter()
        .inspect(|s| s.end(SessionEndReason::Explicit))
        .count()
}
pub fn release_process_state_for_shutdown() {
    // Release the index lock before running any teardown hooks.
    let index = std::mem::take(&mut *LIVE.lock().unwrap());
    for entry in index.into_values() {
        if let Some(session) = entry.upgrade() {
            session.end(SessionEndReason::ProcessExit);
        }
    }
}

/// Retain an admitted native operation across cancellation of its async caller.
pub struct WorkerLease(Arc<dyn Bound>);
impl Drop for WorkerLease {
    fn drop(&mut self) {
        self.0.release_call()
    }
}
pub fn retain_worker(id: &str, owner: &str) -> Option<WorkerLease> {
    let s = find(id)?;
    (s.life().owner == owner && s.retain_call()).then(|| WorkerLease(s))
}
/// Sweep one embedding host's sessions without touching another runtime.
pub fn evict_idle_with_prefix(ttl: Duration, prefix: &str) -> Vec<String> {
    sessions(prefix)
        .into_iter()
        .filter_map(|s| {
            if s.life().closed() {
                return None;
            }
            s.end_idle(ttl);
            s.life().closed().then(|| s.life().id.clone())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::Wire;
    use serde_json::json;

    #[test]
    fn detached_input_stays_cancelled_until_revived() {
        let id = "detached-input-cancellation";
        assert!(!is_session_ending(id));
        assert!(end_session(id));
        assert!(is_session_ending(id));
        assert!(is_session_ended(id));
        assert!(revive_session(id));
        assert!(!is_session_ending(id));
    }

    #[tokio::test]
    async fn only_administrative_revocation_crosses_transport_ownership() {
        let mut wire = Wire::new();
        wire.register_session_tools();
        let call = |tool, label: &str, owner| {
            wire.invoke_transport(tool, json!({"session":label}), Some(owner))
        };
        for label in ["work", "work-2"] {
            assert_ne!(
                call("start_session", label, "cli-a").await.is_error,
                Some(true)
            );
        }
        let foreign = call("get_session", "work", "cli-b").await;
        let missing = call("get_session", "absent", "cli-b").await;
        assert_eq!(foreign.is_error, Some(true));
        assert_eq!(foreign.structured_content, missing.structured_content);
        assert_eq!(
            call("end_session", "work", "cli-b").await.is_error,
            Some(true)
        );

        let id = wire.runtime_session_key("work");
        let retained = find(&id).unwrap();
        assert_eq!(wire.revoke_session("work"), Ok(1));
        assert_eq!(wire.revoke_session("work"), Ok(0));
        assert!(retained.life().finished());
        assert!(!LIVE.lock().unwrap().contains_key(&id));
        let second = wire.runtime_session_key("work-2");
        assert!(has_session_activity(&second));
        wire.drain().await;
        assert!(!LIVE.lock().unwrap().contains_key(&second));
    }

    #[tokio::test]
    async fn idle_revival_is_local_and_dropping_the_wire_releases_the_index() {
        let mut wire = Wire::new();
        wire.register_session_tools();
        let start = || wire.invoke_transport("start_session", json!({"session":"idle"}), Some("a"));
        let id = wire.runtime_session_key("idle");
        start().await;
        assert_eq!(wire.sweep(Duration::ZERO), std::slice::from_ref(&id));
        assert!(!LIVE.lock().unwrap().contains_key(&id));
        assert!(wire.recreates_on_next_call("idle", Some("a")));
        assert!(!wire.recreates_on_next_call("idle", Some("b")));
        start().await;
        assert!(has_session_activity(&id));
        drop(wire);
        assert!(!LIVE.lock().unwrap().contains_key(&id));
    }
}

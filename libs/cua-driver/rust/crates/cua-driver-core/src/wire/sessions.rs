// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use crate::{
    command::Pixels,
    driver::{Life, LivePolicy},
    protocol::ToolResult,
    restrictions::{Decision, PermissionMode, Policy, Restrictions},
    session::{self, SessionEndReason, DEFAULT_SESSION_IDLE_TTL},
    tool_args::parse_typed_input,
};
use cua_driver_contract::{
    EndSessionInput, GetSessionInput, ListSessionsInput, ListSessionsOutput,
    SessionClientKindOutput, SessionLifecycleState, SessionOutput, SessionTransportOutput,
    StartSessionInput,
};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
fn lifecycle_output(snapshot: crate::session::LifecycleSessionSnapshot) -> SessionOutput {
    let cursor_visible = crate::session::cursor_visible(&snapshot.runtime_id);
    let recording_active = crate::session::recording_active(&snapshot.runtime_id);
    SessionOutput {
        session: snapshot.public_label,
        implicit: snapshot.implicit,
        state: if snapshot.ending {
            SessionLifecycleState::Ending
        } else {
            SessionLifecycleState::Active
        },
        client_kind: match snapshot.client_kind {
            crate::session::SessionClientKind::Cli => SessionClientKindOutput::Cli,
            crate::session::SessionClientKind::Direct => SessionClientKindOutput::Direct,
            crate::session::SessionClientKind::Mcp => SessionClientKindOutput::Mcp,
            crate::session::SessionClientKind::PythonSdk => SessionClientKindOutput::PythonSdk,
            crate::session::SessionClientKind::TypescriptSdk => {
                SessionClientKindOutput::TypescriptSdk
            }
        },
        transport: match snapshot.transport {
            crate::session::SessionTransport::Cli => SessionTransportOutput::Cli,
            crate::session::SessionTransport::Daemon => SessionTransportOutput::Daemon,
            crate::session::SessionTransport::McpStdio => SessionTransportOutput::McpStdio,
            crate::session::SessionTransport::McpHttp => SessionTransportOutput::McpHttp,
        },
        cursor_visible,
        recording_active,
        idle_seconds: snapshot.idle.as_secs(),
        expires_in_seconds: snapshot.expires_in.as_secs(),
    }
}
#[async_trait::async_trait]
pub(crate) trait Bound: Send + Sync {
    fn life(&self) -> &Life;
    fn retain_call(&self) -> bool;
    fn release_call(&self);
    fn end(&self, reason: SessionEndReason);
    fn end_idle(&self, ttl: Duration);
    fn recording_active(&self) -> bool;
    fn permits_lifecycle(&self, name: &str, args: &Value) -> bool;
    async fn invoke(&self, name: &str, args: Value, pixels: Pixels, view: bool) -> ToolResult;
}
fn failure(code: &str, reason: &str) -> ToolResult {
    ToolResult::error(reason).with_structured(json!({"code":code}))
}
/// A socket owns the lease, including all its public session labels. The
/// opaque owner is minted here, never read from a set_policy request.
pub struct PolicyLease {
    wire: Arc<Wire>,
    owner: String,
    client: Arc<LivePolicy>,
}

impl PolicyLease {
    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn reserved(id: &str) -> bool {
        id.starts_with("__cua_policy_")
    }

    pub fn set_policy(&self, policy: Policy) {
        self.client.replace(policy);
    }

    pub fn restrictions(&self) -> Restrictions {
        self.wire.driver.base().intersect(&self.client.current())
    }

    fn revoke(&self) -> Vec<Arc<dyn Bound>> {
        let mut clients = self.wire.clients.lock().unwrap();
        if clients.remove(&self.owner).is_none() {
            return vec![];
        }
        let owner = self.wire.runtime_session_key(&self.owner);
        let sessions: Vec<_> = self
            .wire
            .sessions
            .lock()
            .unwrap()
            .values()
            .filter(|s| s.life().owner == owner)
            .cloned()
            .collect();
        drop(clients);
        for session in &sessions {
            session.end(SessionEndReason::ProcessExit);
        }
        sessions
    }

    pub async fn close(self) {
        for session in self.revoke() {
            session.life().wait().await;
            let mut sessions = self.wire.sessions.lock().unwrap();
            // A public label may have been reused by a different client
            // while we waited for the last call to drain.
            let id = &session.life().id;
            if sessions.get(id).is_some_and(|s| Arc::ptr_eq(s, &session)) {
                sessions.remove(id);
            }
        }
    }
}

impl Drop for PolicyLease {
    fn drop(&mut self) {
        self.revoke();
    }
}

impl Wire {
    pub fn set_policy(&self, policy: Policy) {
        self.client.replace(policy);
    }

    pub fn policy_client(
        self: &Arc<Self>,
        provider: Option<Arc<dyn ProtectedConsentProvider>>,
    ) -> PolicyLease {
        let owner = format!("__cua_policy_{}", uuid::Uuid::new_v4());
        let client = Arc::new(LivePolicy::new(Policy::default().into(), provider));
        self.clients
            .lock()
            .unwrap()
            .insert(owner.clone(), client.clone());
        PolicyLease {
            wire: self.clone(),
            owner,
            client,
        }
    }

    /// A closed session's revival rules belong to its runtime. The process
    /// index can forget it as soon as cleanup finishes.
    pub fn recreates_on_next_call(&self, label: &str, transport: Option<&str>) -> bool {
        let owner = self.runtime_session_key(transport.unwrap_or(label));
        self.sessions
            .lock()
            .unwrap()
            .get(&self.runtime_session_key(label))
            .is_some_and(|s| {
                s.life().finished()
                    && match s.life().reason() {
                        SessionEndReason::IdleTimeout => s.life().owner == owner,
                        SessionEndReason::ProcessExit => s.life().owner != owner,
                        _ => false,
                    }
            })
    }

    /// Deny-only daemon control. Pin the exact session before releasing the
    /// map lock so a concurrent restart cannot redirect this revocation.
    pub fn revoke_session(&self, label: &str) -> Result<usize, String> {
        let target = self
            .sessions
            .lock()
            .unwrap()
            .get(&self.runtime_session_key(label))
            .cloned();
        let Some(session) = target.filter(|s| !s.life().finished()) else {
            return Ok(0);
        };
        session.end(SessionEndReason::Explicit);
        if !session.life().finished() || !session.life().failures().is_empty() {
            return Err(format!("Session '{label}' cleanup is incomplete"));
        }
        Ok(1)
    }

    pub async fn invoke(&self, name: &str, args: Value) -> ToolResult {
        self.route(name, args, None, Pixels::Screenshot, false, None)
            .await
    }
    pub async fn invoke_transport(
        &self,
        name: &str,
        args: Value,
        owner: Option<&str>,
    ) -> ToolResult {
        self.route(name, args, owner, Pixels::Screenshot, false, None)
            .await
    }
    /// Human input comes from an authenticated streaming host and already uses native pixels.
    pub async fn invoke_human(&self, name: &str, session: &str, mut args: Value) -> ToolResult {
        let Some(map) = args.as_object_mut() else {
            return failure("invalid_arguments", "expected an object");
        };
        map.insert("session".into(), Value::from(session));
        crate::agent_cursor::set_input_origin(
            &self.runtime_session_key(session),
            crate::agent_cursor::InputOrigin::Human,
        );
        self.invoke_with_native_window_pixels(name, args).await
    }
    pub async fn invoke_with_native_window_pixels(&self, name: &str, args: Value) -> ToolResult {
        self.route(name, args, None, Pixels::Native, false, None)
            .await
    }
    pub async fn invoke_browser_view(&self, args: Value, owner: Option<&str>) -> ToolResult {
        self.route("browser_cdp", args, owner, Pixels::Screenshot, true, None)
            .await
    }
    async fn route(
        &self,
        name: &str,
        mut args: Value,
        transport: Option<&str>,
        pixels: Pixels,
        view: bool,
        delegated: Option<&Arc<dyn Bound>>,
    ) -> ToolResult {
        crate::tool_args::sanitize_reserved_args(&mut args);
        if !self.is_known_tool(name) {
            return ToolResult::error(format!("Unknown tool: {name}"));
        }
        if !args.is_object() {
            return ToolResult::error("tool arguments must be an object")
                .with_structured(json!({"code":"invalid_arguments","tool":name}));
        }
        let label = args["session"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if label
            .as_deref()
            .is_some_and(|l| l.starts_with("__cua_runtime_") || PolicyLease::reserved(l))
        {
            return failure("invalid_arguments", "reserved session identifier");
        }
        let key = label.as_deref().or(transport).unwrap_or("default");
        let client = match transport.filter(|id| PolicyLease::reserved(id)) {
            Some(id) => match self.clients.lock().unwrap().get(id).cloned() {
                Some(policy) => policy,
                None => return transport_closed_refusal(),
            },
            None => self.client.clone(),
        };
        let owner = delegated
            .map(|d| d.life().owner.clone())
            .unwrap_or_else(|| format!("{}{}", self.prefix, transport.unwrap_or(key)));
        let id = format!("{}{key}", self.prefix);
        let lifecycle = matches!(
            name,
            "start_session" | "get_session" | "list_sessions" | "end_session"
        );
        // Tool dispatch refreshes immediately before resolving the target.
        // Lifecycle calls return here without entering that path.
        if lifecycle {
            crate::restrictions::refresh_user_policy().await;
        }
        if lifecycle
            && (self
                .driver
                .base()
                .intersect(&client.current())
                .decision(name, &args)
                != Decision::Allow
                || delegated.is_some_and(|s| !s.permits_lifecycle(name, &args)))
        {
            return protected_refusal("permission_denied", "session operation denied");
        }
        if name == "list_sessions" {
            return self.list(
                (transport.is_some() || delegated.is_some()).then_some(owner),
                args,
            );
        }
        let badge = match name {
            "start_session" => match parse_typed_input::<StartSessionInput>(name, args.clone()) {
                Ok(v) => v.cursor_badge,
                Err(e) => return e,
            },
            "get_session" => {
                if let Err(e) = parse_typed_input::<GetSessionInput>(name, args.clone()) {
                    return e;
                }
                None
            }
            "end_session" => {
                if let Err(e) = parse_typed_input::<EndSessionInput>(name, args.clone()) {
                    return e;
                }
                None
            }
            _ => None,
        };
        let (bound, revived) = {
            // Serialize admission with lease teardown, including the first
            // call for a label not previously seen on this connection.
            let lease = transport
                .filter(|id| PolicyLease::reserved(id))
                .map(|id| (id, self.clients.lock().unwrap()));
            if lease.as_ref().is_some_and(|(id, m)| !m.contains_key(*id)) {
                return transport_closed_refusal();
            }
            let mut map = self.sessions.lock().unwrap();
            drop(lease);
            if !self.is_running() {
                return transport_closed_refusal();
            }
            // A lookup must not reveal whether another transport owns this label.
            let existing = map.get(&id).filter(|s| {
                name != "get_session"
                    || delegated.is_some()
                    || (!s.life().delegated() && s.life().owner == owner)
            });
            if let Some(binding) = delegated {
                if binding.life().closed()
                    || binding.life().expired()
                    || !existing.is_some_and(|s| Arc::ptr_eq(s, binding))
                {
                    return protected_refusal(
                        "permission_denied",
                        "session authorization expired or revoked",
                    );
                }
            } else if existing.is_some_and(|s| s.life().delegated() && !s.life().finished()) {
                return protected_refusal(
                    "permission_denied",
                    "session requires its original handle",
                );
            }
            if let Some(s) = existing {
                let l = s.life();
                if l.owner != owner
                    && !(l.finished()
                        && (name == "start_session" || l.reason() == SessionEndReason::ProcessExit))
                {
                    return session_owned_by_other_transport_refusal(
                        label.as_deref(),
                        session::infer_transport_metadata(&l.owner).0,
                    );
                }
                if l.closed()
                    && name != "end_session"
                    && name != "get_session"
                    && (!l.finished()
                        || name != "start_session"
                            && (l.reason() == SessionEndReason::Explicit
                                || l.reason() == SessionEndReason::ProcessExit && l.owner == owner))
                {
                    return session_ended_refusal(label.as_deref());
                }
            }
            if name == "get_session" {
                return match existing.and_then(|s| s.life().snapshot(DEFAULT_SESSION_IDLE_TTL)) {
                    Some(s) => ToolResult::text("Session status")
                        .with_structured(json!(lifecycle_output(s))),
                    None => failure("session_not_started", "Session has not started"),
                };
            }
            if name == "end_session" {
                let s = existing.cloned();
                drop(map);
                if let Some(s) = s {
                    s.end(SessionEndReason::Explicit);
                    let pending = !s.life().finished();
                    let failures = s.life().failures();
                    if pending || !failures.is_empty() {
                        return ToolResult::error("Session cleanup is incomplete").with_structured(json!({"code":if pending{"session_cleanup_pending"}else{"session_cleanup_partial"},"session":key,"active":false,"cleanup_complete":false,"cleanup_in_progress":pending,"failed_hooks":failures.iter().map(|f|json!({"hook":f.hook,"error":"cleanup failed"})).collect::<Vec<_>>() }));
                    }
                }
                return ToolResult::text(format!("Session '{key}' ended."))
                    .with_structured(json!({"session":key,"active":false}));
            }
            if let Some(s) = existing.filter(|s| !s.life().closed()) {
                (s.clone(), false)
            } else {
                let revived = existing.is_some();
                let s = self.driver.clone().session(
                    Life::new(
                        id.clone(),
                        owner,
                        label.clone(),
                        None,
                        self.driver.base().idle_timeout(),
                    ),
                    Restrictions::default(),
                    self.mode,
                    client,
                );
                session::track(&s);
                map.insert(id.clone(), s.clone());
                (s, revived)
            }
        };
        if revived {
            session::revive_session(&id);
        }
        if name == "start_session" {
            crate::cursor_events::Activity::decode(name, &args).for_session(&id, label.as_deref());
            let response = cua_driver_contract::StartSessionOutput {
                state: cua_driver_contract::SessionStateOutput {
                    session: label.clone().unwrap_or_default(),
                },
                active: true,
                revived,
                cursor_badge: badge,
            };
            return ToolResult::text(format!("Session '{key}' active."))
                .with_structured(json!(response));
        }
        let mut result = bound.invoke(name, args, pixels, view).await;
        restore_public_runtime_result(&mut result, &self.prefix);
        result
    }
    fn list(&self, owner: Option<String>, args: Value) -> ToolResult {
        let Some(owner) = owner else {
            return failure(
                "transport_lease_required",
                "list_sessions requires an authenticated transport lease",
            );
        };
        let input = match parse_typed_input::<ListSessionsInput>("list_sessions", args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let limit = input.limit.unwrap_or(50);
        if !(1..=100).contains(&limit) {
            return failure("invalid_limit", "list_sessions.limit must be from 1 to 100");
        }
        let offset = match input.cursor {
            None => 0,
            Some(s) => match s.strip_prefix("o:").and_then(|s| s.parse::<usize>().ok()) {
                Some(n) => n,
                None => return failure("invalid_cursor", "invalid cursor"),
            },
        };
        let sessions: Vec<_> = self
            .sessions
            .lock()
            .unwrap()
            .values()
            .filter(|s| s.life().owner == owner)
            .filter_map(|s| s.life().snapshot(DEFAULT_SESSION_IDLE_TTL))
            .collect();
        let end = offset.saturating_add(limit as usize).min(sessions.len());
        let next_cursor = (end < sessions.len()).then(|| format!("o:{end}"));
        let out = ListSessionsOutput {
            sessions: sessions
                .into_iter()
                .skip(offset)
                .take(limit as usize)
                .map(lifecycle_output)
                .collect(),
            next_cursor,
        };
        ToolResult::text(format!("{} visible session(s).", out.sessions.len()))
            .with_structured(json!(out))
    }
    pub fn sweep(&self, ttl: Duration) -> Vec<String> {
        let mut ended = vec![];
        let sessions: Vec<_> = self.sessions.lock().unwrap().values().cloned().collect();
        for session in sessions {
            if session.life().closed() {
                continue;
            }
            if session.life().expired() {
                session.end(SessionEndReason::IdleTimeout)
            } else {
                session.end_idle(ttl)
            }
            if session.life().closed() {
                ended.push(session.life().id.clone())
            }
        }
        ended
    }
    pub fn create_trusted_session(
        self: &Arc<Self>,
        r: DelegatedSessionRequest,
    ) -> Result<BoundSession, SessionAuthorizationError> {
        use SessionAuthorizationError::*;
        let ceiling = self.ceiling.as_ref().ok_or(DelegationDisabled)?;
        if !ceiling.modes.contains(&r.mode) {
            return Err(ModeOutsideCeiling);
        }
        if r.ttl.is_zero()
            || r.idle_ttl.is_zero()
            || r.ttl > ceiling.ttl
            || r.idle_ttl > ceiling.idle
            || r.idle_ttl > r.ttl
        {
            return Err(InvalidTtl);
        }
        let restrictions = r
            .capability_manifest
            .as_deref()
            .cloned()
            .unwrap_or_default();
        if r.mode == PermissionMode::Bounded && !restrictions.bounded() {
            return Err(MissingBoundedManifest);
        }
        restrictions
            .validate_for_mode(r.mode)
            .map_err(|_| InvalidManifest)?;
        let mut sessions = self.sessions.lock().unwrap();
        if !self.is_running() {
            return Err(RuntimeUnavailable);
        }
        let id = format!("{}{}", self.prefix, r.public_session);
        let owner = format!("{}{}", self.prefix, r.transport_session);
        if r.public_session.is_empty()
            || r.transport_session.is_empty()
            || sessions
                .values()
                .any(|s| !s.life().finished() && (s.life().id == id || s.life().owner == owner))
        {
            return Err(SessionAlreadyBound);
        }
        let session = self.driver.clone().session(
            Life::new(
                id.clone(),
                owner,
                Some(r.public_session),
                Some(r.ttl),
                Some(r.idle_ttl),
            ),
            restrictions,
            r.mode,
            self.client.clone(),
        );
        session::track(&session);
        sessions.insert(id, session.clone());
        Ok(BoundSession {
            session,
            wire: self.clone(),
        })
    }
}
pub struct BoundSession {
    session: Arc<dyn Bound>,
    wire: Arc<Wire>,
}
impl BoundSession {
    pub async fn invoke(&self, name: &str, mut args: Value) -> Option<ToolResult> {
        if !self.wire.is_running() {
            return None;
        }
        let label = self.session.life().label.as_deref()?;
        if args.get("session").is_some_and(|v| v != label) {
            return Some(protected_refusal(
                "permission_denied",
                "public session substitution is forbidden",
            ));
        }
        crate::tool_args::sanitize_reserved_args(&mut args);
        args["session"] = json!(label);
        Some(
            self.wire
                .route(
                    name,
                    args,
                    None,
                    Pixels::Screenshot,
                    false,
                    Some(&self.session),
                )
                .await,
        )
    }
    pub fn revoke(&self) {
        self.session.end(SessionEndReason::Explicit)
    }
}
impl Drop for BoundSession {
    fn drop(&mut self) {
        self.revoke()
    }
}

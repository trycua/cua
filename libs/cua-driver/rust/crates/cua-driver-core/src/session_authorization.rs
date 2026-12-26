// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Immutable authorization contexts: the authority one tool call runs under.
//!
//! Public session strings are lifecycle labels, not credentials. The daemon's
//! calls therefore run under one process-owned context, and only trusted code
//! in this process (the direct SDK host) can delegate a narrower one, by
//! holding the context itself. No protocol can name or obtain one.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::authority::{compiled_policy, sessions};
use crate::authorization::PermissionMode;
use crate::dispatch_identity::RuntimeScope;
use crate::session_manifest::{now_unix_ms, SessionManifest};

/// Immutable modes and policy bindings a daemon instance may host.
///
/// Modes are an explicit set rather than an ordering: `standard`, `bounded`,
/// and `unrestricted` have different semantics, so none implicitly contains
/// another.
#[derive(Debug, Clone)]
pub struct SessionModeCeiling {
    allowed_modes: HashSet<PermissionMode>,
    unrestricted_acknowledged: bool,
    /// Longest session and idle TTL a trusted host may delegate, or `None`
    /// when it may delegate nothing.
    delegation: Option<(Duration, Duration)>,
    user_policy_sha256: Option<String>,
    managed_policy_sha256: Option<String>,
}

impl SessionModeCeiling {
    fn process(mode: PermissionMode) -> Result<Self, String> {
        Ok(Self {
            allowed_modes: HashSet::from([mode]),
            unrestricted_acknowledged: mode == PermissionMode::Unrestricted,
            delegation: None,
            user_policy_sha256: crate::policy::user_policy_sha256()?,
            managed_policy_sha256: crate::policy::managed_policy_sha256()?,
        })
    }

    /// Build an immutable ceiling for sessions created by trusted host code.
    ///
    /// This constructor is intentionally absent from the agent tool registry.
    /// A host may call it only before its runtime begins accepting actions.
    pub fn for_trusted_sessions(
        allowed_modes: impl IntoIterator<Item = PermissionMode>,
        unrestricted_acknowledged: bool,
        max_session_ttl: Duration,
        max_idle_ttl: Duration,
    ) -> Result<Self, String> {
        let allowed_modes = allowed_modes.into_iter().collect::<HashSet<_>>();
        if allowed_modes.is_empty() {
            return Err("runtime authorization ceiling must allow at least one mode".to_owned());
        }
        if max_session_ttl.is_zero() || max_idle_ttl.is_zero() || max_idle_ttl > max_session_ttl {
            return Err(
                "runtime authorization ceiling TTLs must be non-zero and idle TTL cannot exceed session TTL"
                    .to_owned(),
            );
        }
        if allowed_modes.contains(&PermissionMode::Unrestricted) && !unrestricted_acknowledged {
            return Err(
                "unrestricted runtime ceiling requires trusted launch-time acknowledgement"
                    .to_owned(),
            );
        }
        Ok(Self {
            allowed_modes,
            unrestricted_acknowledged,
            delegation: Some((max_session_ttl, max_idle_ttl)),
            user_policy_sha256: crate::policy::user_policy_sha256()?,
            managed_policy_sha256: crate::policy::managed_policy_sha256()?,
        })
    }

    fn status_json(&self) -> serde_json::Value {
        let mut allowed_modes = self
            .allowed_modes
            .iter()
            .map(|mode| mode.as_str())
            .collect::<Vec<_>>();
        allowed_modes.sort_unstable();
        serde_json::json!({
            "allowed_modes": allowed_modes,
            "unrestricted_acknowledged": self.unrestricted_acknowledged,
            "max_session_ttl_seconds": self.delegation.map(|(ttl, _)| ttl.as_secs()),
            "max_idle_ttl_seconds": self.delegation.map(|(_, idle_ttl)| idle_ttl.as_secs()),
            "policy_hashes_bound": {
                "user": self.user_policy_sha256.is_some(),
                "managed": self.managed_policy_sha256.is_some(),
            },
        })
    }
}

/// Where an authorization context is in its one lifetime. Every phase but
/// `Active` is terminal: neither a tool call nor a lifecycle revival
/// returns a context to `Active`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorizationPhase {
    Active { last_dispatch: Instant },
    IdleExpired,
    Expired,
    Revoked,
}

impl AuthorizationPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active { .. } => "active",
            Self::IdleExpired => "idle_expired",
            Self::Expired => "expired",
            Self::Revoked => "revoked",
        }
    }

    /// Refusal code and message for a phase that denies every call, or
    /// `None` while the context is active.
    pub fn refusal(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Active { .. } => None,
            Self::IdleExpired => Some((
                "permission_denied",
                "authorization context idle timeout exceeded; ask the user or the host to authorize a new session",
            )),
            Self::Expired => Some((
                "permission_denied",
                "authorization context expired; ask the user or the host to authorize a new session",
            )),
            Self::Revoked => Some((
                "authorization_revoked",
                "this session authorization context has been revoked; do not work around it, ask the user before continuing",
            )),
        }
    }
}

/// The one idle and expiry clock behind an authorization context. It merges
/// the context's own TTLs with the capability manifest's declared
/// `expires_after` and `idle_timeout`; the manifest keeps no timer of its
/// own.
#[derive(Debug)]
pub(crate) struct AuthorizationClock {
    expires_at: Option<Instant>,
    manifest_expires_unix_ms: Option<u128>,
    idle_ttl: Option<Duration>,
    phase: Mutex<AuthorizationPhase>,
}

impl AuthorizationClock {
    fn new(
        expires_at: Option<Instant>,
        idle_ttl: Option<Duration>,
        manifest: Option<&SessionManifest>,
    ) -> Self {
        let manifest_idle = manifest.and_then(SessionManifest::idle_timeout);
        Self {
            expires_at,
            manifest_expires_unix_ms: manifest.and_then(SessionManifest::expires_unix_ms),
            idle_ttl: match (idle_ttl, manifest_idle) {
                (Some(context), Some(manifest)) => Some(context.min(manifest)),
                (context, manifest) => context.or(manifest),
            },
            phase: Mutex::new(AuthorizationPhase::Active {
                last_dispatch: Instant::now(),
            }),
        }
    }

    fn advance(&self, phase: &mut AuthorizationPhase, now: Instant) {
        let AuthorizationPhase::Active { last_dispatch } = *phase else {
            return;
        };
        if self.expires_at.is_some_and(|expires| now >= expires)
            || self
                .manifest_expires_unix_ms
                .is_some_and(|expires| expires < now_unix_ms())
        {
            *phase = AuthorizationPhase::Expired;
        } else if self
            .idle_ttl
            .is_some_and(|idle_ttl| now.duration_since(last_dispatch) >= idle_ttl)
        {
            *phase = AuthorizationPhase::IdleExpired;
        }
    }

    fn phase(&self) -> AuthorizationPhase {
        let mut phase = self.phase.lock().unwrap();
        self.advance(&mut phase, Instant::now());
        *phase
    }

    /// Refresh the idle lease, or report the terminal phase that denies the
    /// call, under one lock so a refused call refreshes nothing. The time is
    /// read under the lock, so a delayed caller cannot move the lease back.
    fn commit(&self) -> Result<(), AuthorizationPhase> {
        let mut phase = self.phase.lock().unwrap();
        let now = Instant::now();
        self.advance(&mut phase, now);
        match *phase {
            AuthorizationPhase::Active { .. } => {
                *phase = AuthorizationPhase::Active { last_dispatch: now };
                Ok(())
            }
            terminal => Err(terminal),
        }
    }

    fn revoke(&self) {
        *self.phase.lock().unwrap() = AuthorizationPhase::Revoked;
    }

    #[cfg(test)]
    fn backdate_for_test(&self, by: Duration) {
        if let AuthorizationPhase::Active { last_dispatch } = &mut *self.phase.lock().unwrap() {
            *last_dispatch = last_dispatch.checked_sub(by).unwrap();
        }
    }
}

/// The configured capability manifest is process-wide, so every
/// compatibility context built from it shares one clock: its idle timeout is
/// terminal for the whole daemon instance, and status reports that clock.
fn compatibility_clock(manifest: Option<&SessionManifest>) -> Arc<AuthorizationClock> {
    let policy = compiled_policy();
    let start = || Arc::new(AuthorizationClock::new(None, None, manifest));
    match (manifest, &policy.manifest) {
        (Some(manifest), Ok(Some(configured))) if manifest.sha256() == configured.sha256() => {
            policy.manifest_clock.get_or_init(start).clone()
        }
        _ => start(),
    }
}

/// Phase of the configured capability manifest's process-wide clock, for
/// content-free status output.
#[doc(hidden)]
pub fn configured_manifest_phase() -> Option<AuthorizationPhase> {
    let configured = compiled_policy().manifest.as_ref().ok()?.as_deref()?;
    Some(compatibility_clock(Some(configured)).phase())
}

pub struct EffectiveAuthorizationContext {
    runtime_scope: RuntimeScope,
    mode: PermissionMode,
    /// The public and transport session a trusted host delegated this
    /// context to; `None` for the process context.
    delegated_to: Option<(String, String)>,
    capability_manifest: Option<Arc<SessionManifest>>,
    user_policy_sha256: Option<String>,
    managed_policy_sha256: Option<String>,
    clock: Arc<AuthorizationClock>,
}

impl EffectiveAuthorizationContext {
    /// Opaque process-local generation used to bind mutable runtime resources.
    ///
    /// This value is never serialized or accepted from caller input. Core
    /// dispatch uses it to keep session state, replay registries, element
    /// handles, browser bindings, and teardown scoped to their owning runtime.
    #[doc(hidden)]
    pub fn runtime_scope(&self) -> &RuntimeScope {
        &self.runtime_scope
    }

    #[doc(hidden)]
    pub fn runtime_scope_key(&self) -> String {
        self.runtime_scope.key().to_owned()
    }

    #[doc(hidden)]
    pub fn runtime_session_key(&self, public_session: &str) -> String {
        format!("{}{public_session}", self.runtime_scope.prefix())
    }

    pub fn mode(&self) -> PermissionMode {
        self.mode
    }

    pub fn capability_manifest(&self) -> Option<&SessionManifest> {
        self.capability_manifest.as_deref()
    }

    pub fn public_session(&self) -> Option<&str> {
        self.delegated_to
            .as_ref()
            .map(|(public, _)| public.as_str())
    }

    #[doc(hidden)]
    pub fn transport_session(&self) -> Option<&str> {
        self.delegated_to
            .as_ref()
            .map(|(_, transport)| transport.as_str())
    }

    /// The single source of truth for whether this context still admits
    /// calls. Lifecycle admission and revival read it; they keep no clock of
    /// their own for authorization.
    pub fn phase(&self) -> AuthorizationPhase {
        self.clock.phase()
    }

    pub fn is_expired(&self) -> bool {
        !matches!(self.phase(), AuthorizationPhase::Active { .. })
    }

    #[cfg(test)]
    pub(crate) fn backdate_idle_for_test(&self, by: Duration) {
        self.clock.backdate_for_test(by);
    }

    /// Lifecycle idle TTL selected by a trusted delegated-session host. An
    /// ordinary compatibility context uses the product default instead.
    #[doc(hidden)]
    pub fn lifecycle_idle_ttl_override(&self) -> Option<Duration> {
        self.delegated_to.as_ref().and(self.clock.idle_ttl)
    }

    #[doc(hidden)]
    pub fn user_policy_sha256(&self) -> Option<&str> {
        self.user_policy_sha256.as_deref()
    }

    #[doc(hidden)]
    pub fn managed_policy_sha256(&self) -> Option<&str> {
        self.managed_policy_sha256.as_deref()
    }

    /// Commit one dispatch after tool admission and every typed-resource
    /// check have succeeded. A rejected resource must not refresh the
    /// lifetime lease.
    pub fn commit_authorized_dispatch(&self) -> Result<(), AuthorizationPhase> {
        self.clock.commit()
    }
}

impl std::fmt::Debug for EffectiveAuthorizationContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EffectiveAuthorizationContext")
            .field("mode", &self.mode)
            .field("sessions", &"[redacted]")
            .field("clock", &self.clock)
            .finish_non_exhaustive()
    }
}

/// What a trusted host asks for when it delegates one session.
pub struct DelegatedSessionRequest {
    pub public_session: String,
    pub transport_session: String,
    pub mode: PermissionMode,
    pub ttl: Duration,
    pub idle_ttl: Duration,
    pub capability_manifest: Option<Arc<SessionManifest>>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SessionAuthorizationError {
    #[error("the owning runtime is not accepting new sessions")]
    RuntimeUnavailable,
    #[error("trusted per-session mode delegation is not enabled for this daemon")]
    DelegationDisabled,
    #[error("the requested session mode is outside the daemon authorization ceiling")]
    ModeOutsideCeiling,
    #[error("the public or transport session is already bound to a live authorization context")]
    SessionAlreadyBound,
    #[error("session and idle TTLs must be non-zero and within the daemon ceiling")]
    InvalidTtl,
    #[error("bounded mode requires an immutable capability manifest")]
    MissingBoundedManifest,
    #[error("the capability manifest is invalid for the selected permission mode")]
    InvalidManifest,
}

/// One runtime's source of authorization contexts, under the ceiling its
/// launcher fixed.
///
/// Released callers use [`Self::legacy_context`]. A trusted direct SDK host
/// may also [`delegate`](Self::delegate) narrower contexts; the live ones are
/// kept in the session table, so revoke-all reaches them.
#[derive(Debug)]
pub struct SessionAuthorizationRegistry {
    runtime_scope: RuntimeScope,
    ceiling: SessionModeCeiling,
}

impl SessionAuthorizationRegistry {
    /// Construct the compatibility authorization registry for one runtime.
    ///
    /// The resulting ceiling and default context are frozen from trusted
    /// startup configuration. Runtime owners should retain this registry
    /// instead of repeatedly consulting the process-global compatibility
    /// accessor.
    pub fn process() -> Result<Self, String> {
        let mode = crate::authorization::configured_permission_mode()?;
        SessionModeCeiling::process(mode).map(Self::with_ceiling)
    }

    pub fn with_ceiling(ceiling: SessionModeCeiling) -> Self {
        Self {
            runtime_scope: RuntimeScope::new(uuid::Uuid::new_v4().simple().to_string()),
            ceiling,
        }
    }

    /// The runtime-private key dispatch through this registry's contexts
    /// gives `public_session` (see
    /// [`EffectiveAuthorizationContext::runtime_session_key`]).
    #[doc(hidden)]
    pub fn runtime_session_key(&self, public_session: &str) -> String {
        format!("{}{public_session}", self.runtime_scope.prefix())
    }

    pub fn legacy_context(&self) -> Result<Arc<EffectiveAuthorizationContext>, String> {
        let mode = crate::authorization::configured_permission_mode()?;
        self.compatibility_context(mode, compiled_policy().manifest.clone()?)
    }

    /// Construct the compatibility action context from explicit trusted
    /// runtime options without consulting compatibility environment variables.
    pub fn compatibility_context(
        &self,
        mode: PermissionMode,
        capability_manifest: Option<Arc<SessionManifest>>,
    ) -> Result<Arc<EffectiveAuthorizationContext>, String> {
        if !self.ceiling.allowed_modes.contains(&mode) {
            return Err("compatibility permission mode is outside the runtime ceiling".to_owned());
        }
        if mode == PermissionMode::Bounded && capability_manifest.is_none() {
            return Err("bounded compatibility mode requires a capability manifest".to_owned());
        }
        if let Some(manifest) = capability_manifest.as_ref() {
            manifest.validate_for_mode(mode)?;
        }
        let clock = compatibility_clock(capability_manifest.as_deref());
        Ok(self.context(mode, None, capability_manifest, clock))
    }

    fn context(
        &self,
        mode: PermissionMode,
        delegated_to: Option<(String, String)>,
        capability_manifest: Option<Arc<SessionManifest>>,
        clock: Arc<AuthorizationClock>,
    ) -> Arc<EffectiveAuthorizationContext> {
        Arc::new(EffectiveAuthorizationContext {
            runtime_scope: self.runtime_scope.clone(),
            mode,
            delegated_to,
            capability_manifest,
            user_policy_sha256: self.ceiling.user_policy_sha256.clone(),
            managed_policy_sha256: self.ceiling.managed_policy_sha256.clone(),
            clock,
        })
    }

    /// Mint a context for one session of a trusted host in this process.
    /// Neither its public nor its transport session may be bound to another
    /// live context of this runtime.
    pub fn delegate(
        &self,
        request: DelegatedSessionRequest,
    ) -> Result<Arc<EffectiveAuthorizationContext>, SessionAuthorizationError> {
        let Some((max_ttl, max_idle_ttl)) = self.ceiling.delegation else {
            return Err(SessionAuthorizationError::DelegationDisabled);
        };
        if !self.ceiling.allowed_modes.contains(&request.mode) {
            return Err(SessionAuthorizationError::ModeOutsideCeiling);
        }
        if request.ttl.is_zero()
            || request.idle_ttl.is_zero()
            || request.ttl > max_ttl
            || request.idle_ttl > max_idle_ttl
            || request.idle_ttl > request.ttl
        {
            return Err(SessionAuthorizationError::InvalidTtl);
        }
        match &request.capability_manifest {
            None if request.mode == PermissionMode::Bounded => {
                return Err(SessionAuthorizationError::MissingBoundedManifest);
            }
            Some(manifest) if manifest.validate_for_mode(request.mode).is_err() => {
                return Err(SessionAuthorizationError::InvalidManifest);
            }
            _ => {}
        }
        let clock = AuthorizationClock::new(
            Some(Instant::now() + request.ttl),
            Some(request.idle_ttl),
            request.capability_manifest.as_deref(),
        );
        let context = self.context(
            request.mode,
            Some((request.public_session, request.transport_session)),
            request.capability_manifest,
            Arc::new(clock),
        );
        let mut table = sessions();
        // Prune only this runtime scope so another runtime's delegation cannot
        // evict an expired entry before its owning registry revokes it.
        table
            .delegated
            .retain(|bound| bound.runtime_scope != self.runtime_scope || !bound.is_expired());
        if table.delegated.iter().any(|bound| {
            bound.runtime_scope == self.runtime_scope
                && (bound.public_session() == context.public_session()
                    || bound.transport_session() == context.transport_session())
        }) {
            return Err(SessionAuthorizationError::SessionAlreadyBound);
        }
        table.delegated.push(context.clone());
        Ok(context)
    }

    /// Revoke one delegated context for everyone who still holds it, and
    /// free its session labels.
    pub fn revoke(&self, context: &Arc<EffectiveAuthorizationContext>) -> bool {
        self.revoke_matching(|bound| Arc::ptr_eq(bound, context)) > 0
    }

    /// Revoke every delegated context owned by this runtime generation.
    ///
    /// Runtime shutdown calls this before releasing process ownership so any
    /// outstanding bound action surface fails closed even if a language
    /// binding retains it after the runtime object is shut down.
    pub fn revoke_all(&self) -> usize {
        self.revoke_matching(|_| true)
    }

    fn revoke_matching(
        &self,
        matches: impl Fn(&Arc<EffectiveAuthorizationContext>) -> bool,
    ) -> usize {
        let mut table = sessions();
        let before = table.delegated.len();
        table.delegated.retain(|bound| {
            let revoked = bound.runtime_scope == self.runtime_scope && matches(bound);
            if revoked {
                bound.clock.revoke();
            }
            !revoked
        });
        before - table.delegated.len()
    }

    pub fn status_json(&self) -> serde_json::Value {
        let live = |mode| {
            sessions()
                .delegated
                .iter()
                .filter(|bound| {
                    bound.runtime_scope == self.runtime_scope
                        && bound.mode == mode
                        && !bound.is_expired()
                })
                .count()
        };
        serde_json::json!({
            "daemon_authorization_ceiling": self.ceiling.status_json(),
            "effective_session_mode_source": "process",
            "session_mode_delegation_enabled": self.ceiling.delegation.is_some(),
            "session_mode_delegation_ready": false,
            "session_mode_delegation_blocker": "authenticated_action_connection_required",
            "delegated_session_counts": {
                "standard": live(PermissionMode::Standard),
                "bounded": live(PermissionMode::Bounded),
                "unrestricted": live(PermissionMode::Unrestricted),
            },
        })
    }
}

/// The process registry, or the configuration error that prevented it.
pub(crate) type ConfiguredRegistry = Result<Arc<SessionAuthorizationRegistry>, String>;

pub fn configured_registry() -> Result<Arc<SessionAuthorizationRegistry>, String> {
    // Compiled first: it reads files, which no holder of the table may wait
    // for.
    compiled_policy();
    sessions()
        .registry
        .get_or_insert_with(|| SessionAuthorizationRegistry::process().map(Arc::new))
        .clone()
}

pub fn status_json() -> serde_json::Value {
    match configured_registry() {
        Ok(registry) => registry.status_json(),
        Err(error) => serde_json::json!({
            "daemon_authorization_ceiling": null,
            "effective_session_mode_source": null,
            "session_mode_delegation_enabled": false,
            "session_mode_delegation_ready": false,
            "session_mode_delegation_blocker": "invalid_startup_authorization",
            "session_authorization_error": error,
        }),
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "yaml")]
    use std::io::Write;

    use super::*;

    const MAX_TTL: Duration = Duration::from_secs(24 * 60 * 60);
    const MAX_IDLE_TTL: Duration = Duration::from_secs(60 * 60);
    #[cfg(feature = "yaml")]
    const EVERY_MODE: [PermissionMode; 3] = [
        PermissionMode::Standard,
        PermissionMode::Bounded,
        PermissionMode::Unrestricted,
    ];

    fn registry(modes: impl IntoIterator<Item = PermissionMode>) -> SessionAuthorizationRegistry {
        SessionAuthorizationRegistry::with_ceiling(
            SessionModeCeiling::for_trusted_sessions(modes, true, MAX_TTL, MAX_IDLE_TTL).unwrap(),
        )
    }

    fn request(mode: PermissionMode) -> DelegatedSessionRequest {
        labelled("a", mode)
    }

    fn labelled(label: &str, mode: PermissionMode) -> DelegatedSessionRequest {
        DelegatedSessionRequest {
            public_session: format!("public-{label}"),
            transport_session: format!("transport-{label}"),
            mode,
            ttl: Duration::from_secs(60),
            idle_ttl: Duration::from_secs(30),
            capability_manifest: None,
        }
    }

    #[cfg(feature = "yaml")]
    fn manifest_with_allowed_tool(tool: &str) -> Arc<SessionManifest> {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            file,
            "version: 1\nmode: bounded\nexpires_after: 1h\nidle_timeout: 30m\nallow:\n  tools:\n    - {tool}"
        )
        .unwrap();
        Arc::new(crate::session_manifest::load_manifest(file.path()).unwrap())
    }

    #[test]
    fn process_ceiling_disables_delegation() {
        let registry = SessionAuthorizationRegistry::with_ceiling(
            SessionModeCeiling::process(PermissionMode::Standard).unwrap(),
        );
        assert_eq!(
            registry
                .delegate(request(PermissionMode::Standard))
                .unwrap_err(),
            SessionAuthorizationError::DelegationDisabled
        );
    }

    #[test]
    fn mode_outside_explicit_ceiling_is_denied() {
        assert_eq!(
            registry([PermissionMode::Standard])
                .delegate(request(PermissionMode::Unrestricted))
                .unwrap_err(),
            SessionAuthorizationError::ModeOutsideCeiling
        );
    }

    #[test]
    fn unrestricted_requires_separate_launch_acknowledgement() {
        assert!(SessionModeCeiling::for_trusted_sessions(
            [PermissionMode::Unrestricted],
            false,
            MAX_TTL,
            MAX_IDLE_TTL,
        )
        .is_err());
    }

    #[test]
    fn runtimes_neither_share_labels_nor_revoke_each_others_contexts() {
        let runtime_a = registry([PermissionMode::Standard]);
        let runtime_b = registry([PermissionMode::Standard]);
        let context_a = runtime_a
            .delegate(request(PermissionMode::Standard))
            .unwrap();
        let context_b = runtime_b
            .delegate(request(PermissionMode::Standard))
            .expect("another runtime's label is free");
        assert_ne!(context_a.runtime_scope(), context_b.runtime_scope());

        assert!(!runtime_a.revoke(&context_b));
        assert_eq!(runtime_a.revoke_all(), 1);
        assert_eq!(context_a.phase(), AuthorizationPhase::Revoked);
        assert!(!context_b.is_expired());
        assert_eq!(runtime_b.revoke_all(), 1);
    }

    #[test]
    fn live_public_and_transport_session_labels_are_unique() {
        let registry = registry([PermissionMode::Standard]);
        let _bound = registry
            .delegate(request(PermissionMode::Standard))
            .unwrap();
        for (public, transport) in [
            ("public-a", "transport-a"),
            ("public-a", "transport-b"),
            ("public-b", "transport-a"),
        ] {
            let duplicate = DelegatedSessionRequest {
                public_session: public.to_owned(),
                transport_session: transport.to_owned(),
                ..request(PermissionMode::Standard)
            };
            assert_eq!(
                registry.delegate(duplicate).unwrap_err(),
                SessionAuthorizationError::SessionAlreadyBound
            );
        }
        registry
            .delegate(labelled("b", PermissionMode::Standard))
            .expect("unused labels are free");
        assert_eq!(registry.revoke_all(), 2);
    }

    #[test]
    fn expired_and_revoked_session_labels_can_be_bound_again() {
        let registry = registry([PermissionMode::Standard]);
        let expired = registry
            .delegate(DelegatedSessionRequest {
                ttl: Duration::from_millis(1),
                idle_ttl: Duration::from_millis(1),
                ..request(PermissionMode::Standard)
            })
            .unwrap();
        std::thread::sleep(Duration::from_millis(3));
        let replacement = registry
            .delegate(request(PermissionMode::Standard))
            .expect("expired labels must not remain reserved");
        assert_eq!(expired.phase(), AuthorizationPhase::Expired);
        assert!(registry.revoke(&replacement));
        assert!(!registry.revoke(&replacement));
        let rebound = registry
            .delegate(request(PermissionMode::Standard))
            .expect("revoked labels must not remain reserved");
        assert!(!rebound.is_expired());
        assert_eq!(registry.revoke_all(), 1);
    }

    #[test]
    fn ttl_constraints_fail_closed() {
        let registry = registry([PermissionMode::Standard]);
        let second = Duration::from_secs(1);
        for (ttl, idle_ttl) in [
            (Duration::ZERO, second),
            (second, Duration::ZERO),
            (MAX_TTL + second, second),
            (MAX_TTL, MAX_IDLE_TTL + second),
            (second, second * 2),
        ] {
            assert_eq!(
                registry
                    .delegate(DelegatedSessionRequest {
                        ttl,
                        idle_ttl,
                        ..request(PermissionMode::Standard)
                    })
                    .unwrap_err(),
                SessionAuthorizationError::InvalidTtl
            );
        }
    }

    #[test]
    fn idle_expiry_is_one_terminal_phase_that_a_refused_call_cannot_refresh() {
        let registry = registry([PermissionMode::Standard]);
        let context = registry
            .delegate(request(PermissionMode::Standard))
            .unwrap();
        assert!(matches!(context.phase(), AuthorizationPhase::Active { .. }));
        context.commit_authorized_dispatch().unwrap();
        let counted = || registry.status_json()["delegated_session_counts"]["standard"].clone();
        assert_eq!(counted(), 1);

        context.backdate_idle_for_test(Duration::from_secs(31));
        assert_eq!(context.phase(), AuthorizationPhase::IdleExpired);
        assert_eq!(
            context.commit_authorized_dispatch(),
            Err(AuthorizationPhase::IdleExpired)
        );
        assert_eq!(context.phase(), AuthorizationPhase::IdleExpired);
        assert_eq!(counted(), 0);
    }

    #[test]
    fn absolute_expiry_takes_precedence_over_idle_expiry() {
        let context = registry([PermissionMode::Standard])
            .delegate(DelegatedSessionRequest {
                ttl: Duration::from_millis(5),
                idle_ttl: Duration::from_millis(5),
                ..request(PermissionMode::Standard)
            })
            .unwrap();
        std::thread::sleep(Duration::from_millis(10));
        assert_eq!(context.phase(), AuthorizationPhase::Expired);
        assert_eq!(
            context.commit_authorized_dispatch(),
            Err(AuthorizationPhase::Expired)
        );
    }

    #[test]
    fn revocation_replaces_any_phase_with_revoked() {
        let registry = registry([PermissionMode::Standard]);
        let active = registry
            .delegate(request(PermissionMode::Standard))
            .unwrap();
        let idle = registry
            .delegate(labelled("b", PermissionMode::Standard))
            .unwrap();
        idle.backdate_idle_for_test(Duration::from_secs(31));
        assert_eq!(idle.phase(), AuthorizationPhase::IdleExpired);

        assert_eq!(registry.revoke_all(), 2);
        for context in [&active, &idle] {
            assert_eq!(context.phase(), AuthorizationPhase::Revoked);
            assert!(context.is_expired());
            assert_eq!(
                context.commit_authorized_dispatch(),
                Err(AuthorizationPhase::Revoked)
            );
        }
        assert_eq!(registry.revoke_all(), 0);
    }

    #[test]
    fn delegating_in_one_runtime_does_not_evict_another_runtimes_expired_context() {
        let runtime_a = registry([PermissionMode::Standard]);
        let runtime_b = registry([PermissionMode::Standard]);

        let active_a = runtime_a
            .delegate(request(PermissionMode::Standard))
            .unwrap();
        let idle_a = runtime_a
            .delegate(labelled("b", PermissionMode::Standard))
            .unwrap();
        idle_a.backdate_idle_for_test(Duration::from_secs(31));
        assert_eq!(idle_a.phase(), AuthorizationPhase::IdleExpired);

        let idle_b = runtime_b
            .delegate(labelled("b", PermissionMode::Standard))
            .unwrap();
        idle_b.backdate_idle_for_test(Duration::from_secs(31));
        assert_eq!(idle_b.phase(), AuthorizationPhase::IdleExpired);

        let context_b = runtime_b
            .delegate(labelled("b", PermissionMode::Standard))
            .expect("expired label in the same runtime must be pruned and rebound");
        assert!(!context_b.is_expired());

        assert_eq!(runtime_a.revoke_all(), 2);
        assert_eq!(active_a.phase(), AuthorizationPhase::Revoked);
        assert_eq!(idle_a.phase(), AuthorizationPhase::Revoked);
        assert_eq!(runtime_b.revoke_all(), 1);
        assert_eq!(context_b.phase(), AuthorizationPhase::Revoked);
        assert_eq!(idle_b.phase(), AuthorizationPhase::IdleExpired);
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn manifest_idle_timeout_drives_the_context_clock_in_every_mode() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            file,
            "version: 1\nmode: bounded\nexpires_after: 1h\nidle_timeout: 1s\nresources: {{}}\nallow:\n  tools: [get_config]"
        )
        .unwrap();
        let manifest = Arc::new(crate::session_manifest::load_manifest(file.path()).unwrap());
        let registry = registry(EVERY_MODE);
        for mode in EVERY_MODE {
            let context = registry
                .compatibility_context(mode, Some(manifest.clone()))
                .unwrap();
            assert_eq!(context.lifecycle_idle_ttl_override(), None);
            context.backdate_idle_for_test(Duration::from_secs(2));
            assert_eq!(
                context.phase(),
                AuthorizationPhase::IdleExpired,
                "declared idle timeout must be enforced in {mode:?}"
            );
        }

        // A delegated session takes the shorter of its own and the
        // manifest's idle TTL, and lifecycle idle follows the same clock.
        let context = registry
            .delegate(DelegatedSessionRequest {
                capability_manifest: Some(manifest),
                ..request(PermissionMode::Bounded)
            })
            .unwrap();
        assert_eq!(
            context.lifecycle_idle_ttl_override(),
            Some(Duration::from_secs(1))
        );
        context.backdate_idle_for_test(Duration::from_secs(2));
        assert_eq!(
            context.commit_authorized_dispatch(),
            Err(AuthorizationPhase::IdleExpired)
        );
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn each_context_keeps_its_own_manifest_and_only_bounded_requires_one() {
        let registry = registry(EVERY_MODE);
        assert_eq!(
            registry
                .delegate(request(PermissionMode::Bounded))
                .unwrap_err(),
            SessionAuthorizationError::MissingBoundedManifest
        );
        let hash = |context: &EffectiveAuthorizationContext| {
            context.capability_manifest().unwrap().sha256().to_owned()
        };
        let mut hashes = HashSet::new();
        for (mode, tool) in EVERY_MODE.into_iter().zip(["click", "scroll", "drag"]) {
            let manifest = manifest_with_allowed_tool(tool);
            let context = registry
                .delegate(DelegatedSessionRequest {
                    capability_manifest: Some(manifest.clone()),
                    ..labelled(tool, mode)
                })
                .unwrap();
            assert_eq!(context.mode(), mode);
            assert_eq!(hash(&context), manifest.sha256());
            hashes.insert(hash(&context));
        }
        assert_eq!(hashes.len(), 3);
        assert_eq!(registry.revoke_all(), 3);
    }

    #[test]
    fn status_is_content_free_and_truthful_about_unavailable_binding() {
        let registry = registry([PermissionMode::Standard, PermissionMode::Unrestricted]);
        let _bound = registry
            .delegate(request(PermissionMode::Unrestricted))
            .unwrap();
        let status = registry.status_json();
        assert_eq!(status["session_mode_delegation_enabled"], true);
        assert_eq!(status["session_mode_delegation_ready"], false);
        assert_eq!(
            status["session_mode_delegation_blocker"],
            "authenticated_action_connection_required"
        );
        assert_eq!(status["delegated_session_counts"]["unrestricted"], 1);
        let serialized = serde_json::to_string(&status).unwrap();
        assert!(!serialized.contains("public-a"));
        assert!(!serialized.contains("transport-a"));
        assert_eq!(registry.revoke_all(), 1);
    }

    #[test]
    fn debug_output_redacts_session_labels_and_the_runtime_scope() {
        let context = registry([PermissionMode::Standard])
            .delegate(request(PermissionMode::Standard))
            .unwrap();
        let debug = format!("{context:?}");
        for secret in ["public-a", "transport-a", context.runtime_scope().key()] {
            assert!(!debug.contains(secret), "{debug}");
        }
    }
}

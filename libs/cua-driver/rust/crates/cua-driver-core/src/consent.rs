// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Trusted host authorization seam.
//!
//! Ordinary MCP elicitation, tool arguments, inherited stdio, files, and
//! environment variables never implement this trait. A provider is installed
//! in-process by a trusted host/platform adapter and returns its decision
//! directly to the daemon, bound to the exact request digest. Out-of-process
//! implementations must authenticate their private channel before adapting it
//! to this interface.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::authorization::{ModeBehavior, PermissionMode, RiskClass, ENFORCEMENT_ADAPTERS};
use crate::dispatch_identity::DispatchIdentity;
use crate::session::{EpisodeId, EpisodeStatus};

const DEFAULT_REQUEST_TTL: Duration = Duration::from_secs(2 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsentAction {
    Accept,
    Decline,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDecision {
    pub action: ConsentAction,
    pub request_digest: String,
}

/// Exact, bounded request rendered by a protected provider. `resource` is
/// typed by the caller and never copied into telemetry or refusal strings.
#[derive(Debug, Clone, Serialize)]
pub struct ConsentRequest {
    pub schema: &'static str,
    pub nonce: String,
    pub generation: u64,
    pub daemon_instance: String,
    pub permission_mode: PermissionMode,
    pub managed_policy_sha256: Option<String>,
    pub user_policy_sha256: Option<String>,
    pub operation: String,
    pub risk_class: RiskClass,
    pub public_session: String,
    pub transport_session: String,
    pub resource: Value,
    pub human_summary: String,
    pub expires_unix_ms: u128,
    pub request_digest: String,
}

/// Trusted integration contract. The embedding host decides how to obtain
/// authorization. Cua never requires the host to render a particular UI.
#[async_trait]
pub trait ProtectedConsentProvider: Send + Sync + 'static {
    fn provider_id(&self) -> &'static str;

    async fn request_consent(&self, request: &ConsentRequest) -> Result<ProviderDecision, String>;

    /// Time since the trusted host last saw a person at this computer, or
    /// `None` when the host has no presence source. The driver never watches
    /// keyboard or mouse input itself; only the host reports presence, and
    /// nothing on the agent-facing tool surface can set it. `None` turns
    /// browser watch mode off (see [`crate::browser::sensitive_origin`]).
    fn host_idle(&self) -> Option<Duration> {
        None
    }
}

#[derive(Debug, Clone)]
pub struct ProtectedGrant {
    pub id: Uuid,
    pub provider_id: &'static str,
    pub request_digest: String,
    revoked: Arc<AtomicBool>,
}

impl ProtectedGrant {
    pub fn is_live(&self) -> bool {
        !self.revoked.load(Ordering::Acquire)
    }

    pub fn revoke(&self) {
        self.revoked.store(true, Ordering::Release);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConsentError {
    #[error("no request-bound confirmation provider is available")]
    Unavailable,
    #[error("confirmation was declined")]
    Declined,
    #[error("confirmation was canceled")]
    Canceled,
    #[error("confirmation provider failed: {0}")]
    Provider(String),
    #[error("{0}")]
    ProtectedScope(crate::tool::ProtectedResourceScopeError),
    #[error("confirmation response did not match the exact request digest")]
    DigestMismatch,
    #[error("confirmation expired before activation")]
    Expired,
    #[error("protected resource is outside the capability manifest: {0}")]
    BoundedResource(String),
}

#[derive(Clone)]
pub struct ApprovalBroker {
    daemon_instance: Arc<str>,
    next_generation: Arc<AtomicU64>,
    provider: Option<Arc<dyn ProtectedConsentProvider>>,
}

impl ApprovalBroker {
    pub fn unavailable() -> Self {
        Self::new(None)
    }

    pub fn new(provider: Option<Arc<dyn ProtectedConsentProvider>>) -> Self {
        Self {
            daemon_instance: Arc::from(Uuid::new_v4().to_string()),
            next_generation: Arc::new(AtomicU64::new(1)),
            provider,
        }
    }

    /// The trusted host's idle time, or `None` without a presence source.
    pub fn host_idle(&self) -> Option<Duration> {
        self.provider
            .as_ref()
            .and_then(|provider| provider.host_idle())
    }

    pub fn provider_id(&self) -> Option<&'static str> {
        self.provider
            .as_ref()
            .map(|provider| provider.provider_id())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn request(
        &self,
        permission_mode: PermissionMode,
        operation: impl Into<String>,
        risk_class: RiskClass,
        public_session: impl Into<String>,
        transport_session: impl Into<String>,
        resource: Value,
        human_summary: impl Into<String>,
    ) -> ConsentRequest {
        self.request_bound(
            permission_mode,
            operation,
            risk_class,
            public_session,
            transport_session,
            resource,
            human_summary,
            crate::policy::managed_policy_sha256().ok().flatten(),
            crate::policy::user_policy_sha256().ok().flatten(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn request_bound(
        &self,
        permission_mode: PermissionMode,
        operation: impl Into<String>,
        risk_class: RiskClass,
        public_session: impl Into<String>,
        transport_session: impl Into<String>,
        resource: Value,
        human_summary: impl Into<String>,
        managed_policy_sha256: Option<String>,
        user_policy_sha256: Option<String>,
    ) -> ConsentRequest {
        let expires_unix_ms = now_unix_ms() + DEFAULT_REQUEST_TTL.as_millis();
        let mut request = ConsentRequest {
            schema: "cua-protected-consent-request-v1",
            nonce: Uuid::new_v4().to_string(),
            generation: self.next_generation.fetch_add(1, Ordering::Relaxed),
            daemon_instance: self.daemon_instance.to_string(),
            permission_mode,
            managed_policy_sha256,
            user_policy_sha256,
            operation: operation.into(),
            risk_class,
            public_session: public_session.into(),
            transport_session: transport_session.into(),
            resource,
            human_summary: human_summary.into(),
            expires_unix_ms,
            request_digest: String::new(),
        };
        request.request_digest = digest_request(&request);
        request
    }

    pub async fn approve(&self, request: &ConsentRequest) -> Result<ProtectedGrant, ConsentError> {
        let provider = self.provider.as_ref().ok_or(ConsentError::Unavailable)?;
        if request.expires_unix_ms < now_unix_ms() {
            return Err(ConsentError::Expired);
        }
        if request.request_digest != digest_request(request) {
            return Err(ConsentError::DigestMismatch);
        }
        let decision = tokio::time::timeout(remaining(request)?, provider.request_consent(request))
            .await
            .map_err(|_| ConsentError::Provider("request timed out".to_owned()))?
            .map_err(ConsentError::Provider)?;
        if decision.request_digest != request.request_digest {
            return Err(ConsentError::DigestMismatch);
        }
        match decision.action {
            ConsentAction::Accept => {}
            ConsentAction::Decline => return Err(ConsentError::Declined),
            ConsentAction::Cancel => return Err(ConsentError::Canceled),
        }
        if request.expires_unix_ms < now_unix_ms() {
            return Err(ConsentError::Expired);
        }
        Ok(ProtectedGrant {
            id: Uuid::new_v4(),
            provider_id: provider.provider_id(),
            request_digest: request.request_digest.clone(),
            revoked: Arc::new(AtomicBool::new(false)),
        })
    }

    pub async fn revoke(&self, grant: &ProtectedGrant) {
        grant.revoke();
    }
}

/// A grant belongs to the runtime, lifecycle session and transport of the
/// call that was approved, exactly as its [`DispatchIdentity`] names them.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ResourceGrantKey {
    runtime_scope: String,
    lifecycle: Option<String>,
    transport: Option<String>,
    /// The lifecycle episode the grant was approved in, when the session had
    /// one. A later episode of the same label never finds it.
    episode: Option<EpisodeId>,
    adapter_id: String,
    resource_digest: String,
}

impl ResourceGrantKey {
    fn same_resource(&self, other: &Self) -> bool {
        Self {
            episode: None,
            ..self.clone()
        } == Self {
            episode: None,
            ..other.clone()
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResourceGrant {
    pub adapter_id: String,
    pub resource_digest: String,
    pub protected: ProtectedGrant,
    mode: PermissionMode,
    managed_policy_sha256: Option<String>,
    user_policy_sha256: Option<String>,
    created_at: Instant,
    last_used_at: Instant,
    idle_ttl: Duration,
    absolute_ttl: Duration,
}

impl ResourceGrant {
    pub fn is_live(&self) -> bool {
        self.protected.is_live()
    }

    fn expired(&self, now: Instant) -> bool {
        !self.is_live()
            || now.duration_since(self.last_used_at) >= self.idle_ttl
            || now.duration_since(self.created_at) >= self.absolute_ttl
    }
}

/// Per-runtime store and admission coordinator for every protected resource
/// adapter beyond existing-profile attachment.
///
/// Only canonical resource digests become map keys. Raw paths, text, page
/// content, selectors, and typed input are never retained by this store.
pub struct ProtectedResourceGrants {
    broker: Arc<ApprovalBroker>,
    grants: Mutex<HashMap<ResourceGrantKey, ResourceGrant>>,
    admission: tokio::sync::Mutex<()>,
}

/// Runtime-owned proof that a process was created and remains managed by Cua.
///
/// Tool arguments can select a PID but can never populate this store. Every
/// record includes an OS-attested fingerprint so PID reuse cannot inherit
/// ownership. The caller must re-attest the process at each use.
#[derive(Default)]
pub struct ProtectedResourceOwnershipStore {
    processes_by_session: Mutex<HashMap<String, HashMap<i64, crate::browser::ProcessFingerprint>>>,
}

impl ProtectedResourceOwnershipStore {
    pub fn mark_driver_owned_process(
        &self,
        session: &str,
        fingerprint: crate::browser::ProcessFingerprint,
    ) {
        self.processes_by_session
            .lock()
            .unwrap()
            .entry(session.to_owned())
            .or_default()
            .insert(fingerprint.pid, fingerprint);
    }

    /// Transitional helper for tests and adapters that have not yet learned a
    /// complete fingerprint. A PID-only record never validates against a
    /// platform fingerprint that contains a start time.
    pub fn mark_driver_owned_pid(&self, session: &str, pid: i64) {
        self.mark_driver_owned_process(
            session,
            crate::browser::ProcessFingerprint {
                pid,
                start_time: None,
                executable: None,
            },
        );
    }

    pub fn is_driver_owned_pid(&self, session: &str, pid: i64) -> bool {
        self.processes_by_session
            .lock()
            .unwrap()
            .get(session)
            .is_some_and(|processes| processes.contains_key(&pid))
    }

    /// Re-prove ownership against a fresh platform fingerprint. Identity drift
    /// is terminal for the record and removes it immediately.
    pub fn reprove_driver_owned_process(
        &self,
        session: &str,
        current: &crate::browser::ProcessFingerprint,
    ) -> bool {
        let mut sessions = self.processes_by_session.lock().unwrap();
        let Some(processes) = sessions.get_mut(session) else {
            return false;
        };
        let matches = processes
            .get(&current.pid)
            .is_some_and(|recorded| recorded.matches(current));
        if !matches {
            processes.remove(&current.pid);
        }
        if processes.is_empty() {
            sessions.remove(session);
        }
        matches
    }

    /// Forget one launched process instance. A later launch that reused its
    /// pid keeps its own record.
    pub fn remove_process(&self, session: &str, process: &crate::browser::ProcessFingerprint) {
        let mut sessions = self.processes_by_session.lock().unwrap();
        let Some(processes) = sessions.get_mut(session) else {
            return;
        };
        if processes.get(&process.pid) == Some(process) {
            processes.remove(&process.pid);
        }
        if processes.is_empty() {
            sessions.remove(session);
        }
    }

    pub fn remove_session(&self, session: &str) {
        self.processes_by_session.lock().unwrap().remove(session);
    }
}

impl ProtectedResourceGrants {
    pub fn new(broker: Arc<ApprovalBroker>) -> Self {
        Self {
            broker,
            grants: Mutex::new(HashMap::new()),
            admission: tokio::sync::Mutex::new(()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn authorize(
        &self,
        context: &crate::session_authorization::EffectiveAuthorizationContext,
        adapter_id: &str,
        risk_class: RiskClass,
        identity: &DispatchIdentity,
        resource: Value,
        human_summary: &str,
        idle_ttl: Duration,
        absolute_ttl: Duration,
    ) -> Result<Option<ResourceGrant>, ConsentError> {
        let descriptor = ENFORCEMENT_ADAPTERS
            .iter()
            .find(|descriptor| descriptor.id == adapter_id)
            .ok_or_else(|| {
                ConsentError::Provider(format!(
                    "protected resource adapter '{adapter_id}' is not registered"
                ))
            })?;
        if let Some(manifest) = context.capability_manifest() {
            manifest
                .authorize_protected_resource(adapter_id, &resource)
                .map_err(ConsentError::BoundedResource)?;
        }
        let profile_behavior = if adapter_id == "process_control"
            && context.mode() == PermissionMode::Standard
            && resource
                .get("driver_owned")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            // Standard's process-control capability is ownership-dependent:
            // an attested runtime-launched process remains available, while a
            // foreign process is denied before approval. Manifest scope is an
            // additional ceiling and never replaces that ownership proof.
            ModeBehavior::Allow
        } else {
            descriptor.profile_behavior.for_mode(context.mode())
        };
        match profile_behavior {
            ModeBehavior::Allow => return Ok(None),
            ModeBehavior::Deny => {
                return Err(ConsentError::Provider(format!(
                    "adapter '{adapter_id}' is denied in {} mode",
                    context.mode().as_str()
                )))
            }
            ModeBehavior::AllowWithoutGrant => {
                context.capability_manifest().ok_or_else(|| {
                    ConsentError::BoundedResource(
                        "bounded mode has no approved capability manifest".to_owned(),
                    )
                })?;
                return Ok(None);
            }
            ModeBehavior::RequireGrant => {}
        }
        // A grant belongs to the episode it was approved in. A session that is
        // already ending or ended gets an approval for this call only.
        let episode = episode_status(identity.lifecycle());
        let cacheable = matches!(episode, EpisodeStatus::Absent | EpisodeStatus::Live(_));
        let resource_digest = digest_resource(adapter_id, &resource);
        let key = resource_grant_key(
            identity,
            live_episode(episode),
            adapter_id,
            &resource_digest,
        );
        if cacheable {
            if let Some(grant) = self.lookup(&key, context) {
                return Ok(Some(grant));
            }
        }

        // Collapse concurrent requests for the same or different protected
        // resources into a single provider turn. Re-check after waiting so a
        // peer that just approved the same exact scope supplies the grant.
        let _admission = self.admission.lock().await;
        if cacheable {
            // An end that landed while this call waited for its turn cancels
            // it before anyone is asked.
            if episode_status(identity.lifecycle()) != episode {
                return Err(ConsentError::Canceled);
            }
            if let Some(grant) = self.lookup(&key, context) {
                return Ok(Some(grant));
            }
        }

        // The person is shown the context's own labels when it has them.
        let public_session = context
            .public_session()
            .or(identity.lifecycle())
            .unwrap_or("compatibility");
        let transport_session = context.transport_session().unwrap_or(public_session);
        let request = self.broker.request_bound(
            context.mode(),
            adapter_id,
            risk_class,
            public_session,
            transport_session,
            resource,
            human_summary,
            context.managed_policy_sha256().map(str::to_owned),
            context.user_policy_sha256().map(str::to_owned),
        );
        let protected = match context.mode() {
            PermissionMode::Standard => self.broker.approve(&request).await?,
            PermissionMode::Bounded | PermissionMode::Unrestricted => {
                unreachable!("handled before protected admission")
            }
        };
        let now = Instant::now();
        let grant = ResourceGrant {
            adapter_id: adapter_id.to_owned(),
            resource_digest,
            protected,
            mode: context.mode(),
            managed_policy_sha256: context.managed_policy_sha256().map(str::to_owned),
            user_policy_sha256: context.user_policy_sha256().map(str::to_owned),
            created_at: now,
            last_used_at: now,
            idle_ttl,
            absolute_ttl,
        };
        if cacheable {
            // An episode that ended while the person decided, whether queued
            // behind another prompt or accepted after the end, keeps nothing.
            // The check holds the grant lock, which the session-end hook's
            // revocation takes after the end is recorded, so an end that lands
            // after the check still revokes this grant.
            let mut grants = self.grants.lock().unwrap();
            if episode_status(identity.lifecycle()) != episode {
                grant.protected.revoke();
                return Err(ConsentError::Canceled);
            }
            grants.insert(key, grant.clone());
        }
        Ok(Some(grant))
    }

    fn lookup(
        &self,
        key: &ResourceGrantKey,
        context: &crate::session_authorization::EffectiveAuthorizationContext,
    ) -> Option<ResourceGrant> {
        let now = Instant::now();
        let mut grants = self.grants.lock().unwrap();
        let grant = grants.get_mut(key)?;
        if grant.expired(now)
            || grant.mode != context.mode()
            || grant.managed_policy_sha256.as_deref() != context.managed_policy_sha256()
            || grant.user_policy_sha256.as_deref() != context.user_policy_sha256()
        {
            if let Some(expired) = grants.remove(key) {
                expired.protected.revoke();
            }
            return None;
        }
        grant.last_used_at = now;
        Some(grant.clone())
    }

    pub fn revoke_session(&self, session: &str) -> Vec<ProtectedGrant> {
        let mut removed = Vec::new();
        self.grants.lock().unwrap().retain(|key, grant| {
            let keep = key.lifecycle.as_deref() != Some(session);
            if !keep {
                grant.protected.revoke();
                removed.push(grant.protected.clone());
            }
            keep
        });
        removed
    }

    pub fn revoke_resource(
        &self,
        identity: &DispatchIdentity,
        adapter_id: &str,
        resource: &Value,
    ) -> Option<ProtectedGrant> {
        let digest = digest_resource(adapter_id, resource);
        let key = resource_grant_key(identity, None, adapter_id, &digest);
        let mut removed = None;
        self.grants.lock().unwrap().retain(|granted, grant| {
            let keep = !granted.same_resource(&key);
            if !keep {
                grant.protected.revoke();
                removed = Some(grant.protected.clone());
            }
            keep
        });
        removed
    }

    pub fn revoke_all(&self) -> Vec<ProtectedGrant> {
        let mut grants = self.grants.lock().unwrap();
        let removed = grants
            .drain()
            .map(|(_, grant)| {
                grant.protected.revoke();
                grant.protected
            })
            .collect();
        removed
    }

    pub fn broker(&self) -> &Arc<ApprovalBroker> {
        &self.broker
    }
}

impl Drop for ProtectedResourceGrants {
    fn drop(&mut self) {
        for (_, grant) in self.grants.get_mut().unwrap().drain() {
            grant.protected.revoke();
        }
    }
}

fn resource_grant_key(
    identity: &DispatchIdentity,
    episode: Option<EpisodeId>,
    adapter_id: &str,
    resource_digest: &str,
) -> ResourceGrantKey {
    ResourceGrantKey {
        runtime_scope: identity.runtime().key().to_owned(),
        lifecycle: identity.lifecycle().map(str::to_owned),
        transport: identity.transport().map(str::to_owned),
        episode,
        adapter_id: adapter_id.to_owned(),
        resource_digest: resource_digest.to_owned(),
    }
}

fn episode_status(lifecycle_session: Option<&str>) -> EpisodeStatus {
    lifecycle_session.map_or(EpisodeStatus::Absent, crate::session::episode_status)
}

fn live_episode(status: EpisodeStatus) -> Option<EpisodeId> {
    match status {
        EpisodeStatus::Live(id) => Some(id),
        EpisodeStatus::Absent | EpisodeStatus::Ending(_) | EpisodeStatus::Ended(_) => None,
    }
}

fn digest_resource(adapter_id: &str, resource: &Value) -> String {
    let canonical = serde_json::json!({
        "adapter_id": adapter_id,
        "resource": resource,
    });
    let bytes = serde_json::to_vec(&canonical).expect("serialize protected resource");
    format!("{:x}", Sha256::digest(bytes))
}

fn now_unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn remaining(request: &ConsentRequest) -> Result<Duration, ConsentError> {
    let remaining_ms = request
        .expires_unix_ms
        .checked_sub(now_unix_ms())
        .ok_or(ConsentError::Expired)?;
    let remaining_ms = u64::try_from(remaining_ms).unwrap_or(u64::MAX);
    if remaining_ms == 0 {
        return Err(ConsentError::Expired);
    }
    Ok(Duration::from_millis(remaining_ms))
}

fn digest_request(request: &ConsentRequest) -> String {
    let canonical = serde_json::json!({
        "schema": request.schema,
        "nonce": request.nonce,
        "generation": request.generation,
        "daemon_instance": request.daemon_instance,
        "permission_mode": request.permission_mode,
        "managed_policy_sha256": request.managed_policy_sha256,
        "user_policy_sha256": request.user_policy_sha256,
        "operation": request.operation,
        "risk_class": request.risk_class,
        "public_session": request.public_session,
        "transport_session": request.transport_session,
        "resource": request.resource,
        "human_summary": request.human_summary,
        "expires_unix_ms": request.expires_unix_ms,
    });
    let bytes = serde_json::to_vec(&canonical).expect("serialize protected consent request");
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "yaml")]
    use std::io::Write;

    struct FakeProvider {
        action: ConsentAction,
        replace_digest: bool,
        requests: AtomicU64,
    }

    #[async_trait]
    impl ProtectedConsentProvider for FakeProvider {
        fn provider_id(&self) -> &'static str {
            "test.protected-provider"
        }

        async fn request_consent(
            &self,
            request: &ConsentRequest,
        ) -> Result<ProviderDecision, String> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            Ok(ProviderDecision {
                action: self.action,
                request_digest: if self.replace_digest {
                    "forged".to_owned()
                } else {
                    request.request_digest.clone()
                },
            })
        }
    }

    fn provider(action: ConsentAction) -> Arc<FakeProvider> {
        Arc::new(FakeProvider {
            action,
            replace_digest: false,
            requests: AtomicU64::new(0),
        })
    }

    fn request(broker: &ApprovalBroker) -> ConsentRequest {
        broker.request(
            PermissionMode::Standard,
            "browser_prepare.existing_profile",
            RiskClass::R2,
            "public-session",
            "transport-session",
            serde_json::json!({"pid": 42, "window_id": 7}),
            "Attach to Chromium window 7",
        )
    }

    fn authorization_context(
        mode: PermissionMode,
    ) -> Arc<crate::session_authorization::EffectiveAuthorizationContext> {
        let ceiling = crate::session_authorization::SessionModeCeiling::for_trusted_sessions(
            [mode],
            mode == PermissionMode::Unrestricted,
            Duration::from_secs(60),
            Duration::from_secs(30),
        )
        .unwrap();
        crate::session_authorization::SessionAuthorizationRegistry::with_ceiling(ceiling)
            .compatibility_context(mode, None)
            .unwrap()
    }

    fn identity(
        context: &crate::session_authorization::EffectiveAuthorizationContext,
        label: &str,
    ) -> DispatchIdentity {
        identity_over(context, label, None)
    }

    fn identity_over(
        context: &crate::session_authorization::EffectiveAuthorizationContext,
        label: &str,
        transport: Option<&str>,
    ) -> DispatchIdentity {
        DispatchIdentity::resolve(
            crate::dispatch_identity::RuntimeScope::new(context.runtime_scope_key()),
            None,
            transport,
            &serde_json::json!({ "session": label }),
            true,
        )
    }

    #[cfg(feature = "yaml")]
    fn authorization_context_with_manifest(
        mode: PermissionMode,
    ) -> Arc<crate::session_authorization::EffectiveAuthorizationContext> {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            file,
            "version: 1\nmode: bounded\nexpires_after: 1h\nidle_timeout: 30m\nresources:\n  desktop:\n    windows:\n      - pid: 42\n        window_id: 7\nallow:\n  tools: [click]"
        )
        .unwrap();
        let manifest = Arc::new(crate::session_manifest::load_manifest(file.path()).unwrap());
        let ceiling = crate::session_authorization::SessionModeCeiling::for_trusted_sessions(
            [mode],
            mode == PermissionMode::Unrestricted,
            Duration::from_secs(60),
            Duration::from_secs(30),
        )
        .unwrap();
        crate::session_authorization::SessionAuthorizationRegistry::with_ceiling(ceiling)
            .compatibility_context(mode, Some(manifest))
            .unwrap()
    }

    #[test]
    fn process_ownership_requires_the_same_attested_process_instance() {
        let store = ProtectedResourceOwnershipStore::default();
        let recorded = crate::browser::ProcessFingerprint {
            pid: 42,
            start_time: Some(100),
            executable: Some("/Applications/Fixture.app/Contents/MacOS/Fixture".to_owned()),
        };
        store.mark_driver_owned_process("runtime:session", recorded.clone());
        assert!(store.reprove_driver_owned_process("runtime:session", &recorded));

        let reused = crate::browser::ProcessFingerprint {
            start_time: Some(101),
            ..recorded.clone()
        };
        assert!(!store.reprove_driver_owned_process("runtime:session", &reused));
        assert!(
            !store.is_driver_owned_pid("runtime:session", 42),
            "identity drift must remove launch provenance"
        );
    }

    #[test]
    fn provider_identity_is_runtime_scoped() {
        let with_provider = crate::tool::ToolRegistry::new_with_protected_consent_provider(Some(
            provider(ConsentAction::Accept),
        ));
        let without_provider = crate::tool::ToolRegistry::new();

        assert_eq!(
            with_provider.authorization_status_json()["authorization_host"],
            "test.protected-provider"
        );
        assert_eq!(
            without_provider.authorization_status_json()["authorization_host"],
            serde_json::Value::Null
        );
    }

    #[tokio::test]
    async fn standard_routine_resources_never_request_host_authorization() {
        let provider = provider(ConsentAction::Accept);
        let broker = Arc::new(ApprovalBroker::new(Some(provider.clone())));
        let grants = ProtectedResourceGrants::new(broker);
        let context = authorization_context(PermissionMode::Standard);

        assert!(grants
            .authorize(
                &context,
                "private_observation",
                RiskClass::R2,
                &identity(&context, "public-a"),
                serde_json::json!({"pid": 42, "window_id": 7}),
                "Observe app window 7",
                Duration::from_secs(30),
                Duration::from_secs(60),
            )
            .await
            .unwrap()
            .is_none());
        assert!(grants
            .authorize(
                &context,
                "private_observation",
                RiskClass::R2,
                &identity(&context, "public-a"),
                serde_json::json!({"pid": 42, "window_id": 7}),
                "Observe app window 7",
                Duration::from_secs(30),
                Duration::from_secs(60),
            )
            .await
            .unwrap()
            .is_none());
        assert_eq!(provider.requests.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn standard_and_unrestricted_routine_actions_skip_the_broker() {
        let provider = provider(ConsentAction::Accept);
        let broker = Arc::new(ApprovalBroker::new(Some(provider.clone())));
        let grants = ProtectedResourceGrants::new(broker);
        let standard = authorization_context(PermissionMode::Standard);
        assert!(grants
            .authorize(
                &standard,
                "desktop_input",
                RiskClass::R1,
                &identity(&standard, "public-a"),
                serde_json::json!({"pid": 42, "window_id": 7}),
                "Control app window 7",
                Duration::from_secs(30),
                Duration::from_secs(60),
            )
            .await
            .unwrap()
            .is_none());
        let revoked = grants.revoke_session(&standard.runtime_session_key("public-a"));
        assert!(revoked.is_empty());

        let unrestricted = authorization_context(PermissionMode::Unrestricted);
        assert!(grants
            .authorize(
                &unrestricted,
                "desktop_input",
                RiskClass::R1,
                &identity(&unrestricted, "public-b"),
                serde_json::json!({"pid": 9, "window_id": 2}),
                "Control app window 2",
                Duration::from_secs(30),
                Duration::from_secs(60),
            )
            .await
            .unwrap()
            .is_none());
        assert_eq!(provider.requests.load(Ordering::SeqCst), 0);
    }

    #[cfg(feature = "yaml")]
    #[tokio::test]
    async fn capability_manifest_resources_narrow_standard_and_unrestricted_without_prompting() {
        for mode in [PermissionMode::Standard, PermissionMode::Unrestricted] {
            let provider = provider(ConsentAction::Accept);
            let grants =
                ProtectedResourceGrants::new(Arc::new(ApprovalBroker::new(Some(provider.clone()))));
            let context = authorization_context_with_manifest(mode);

            assert!(grants
                .authorize(
                    &context,
                    "desktop_input",
                    RiskClass::R1,
                    &identity(&context, "public-a"),
                    serde_json::json!({"kind": "window_input", "pid": 42, "window_id": 7}),
                    "Control the declared window",
                    Duration::from_secs(30),
                    Duration::from_secs(60),
                )
                .await
                .is_ok());
            assert!(grants
                .authorize(
                    &context,
                    "desktop_input",
                    RiskClass::R1,
                    &identity(&context, "public-a"),
                    serde_json::json!({"kind": "window_input", "pid": 42, "window_id": 8}),
                    "Control an undeclared window",
                    Duration::from_secs(30),
                    Duration::from_secs(60),
                )
                .await
                .is_err());
            assert_eq!(provider.requests.load(Ordering::SeqCst), 0);
        }
    }

    /// Accepts each prompt only when the test releases it.
    struct GatedProvider {
        gate: tokio::sync::Semaphore,
        requests: AtomicU64,
    }

    #[async_trait]
    impl ProtectedConsentProvider for GatedProvider {
        fn provider_id(&self) -> &'static str {
            "test.gated-provider"
        }

        async fn request_consent(
            &self,
            request: &ConsentRequest,
        ) -> Result<ProviderDecision, String> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            self.gate.acquire().await.unwrap().forget();
            Ok(ProviderDecision {
                action: ConsentAction::Accept,
                request_digest: request.request_digest.clone(),
            })
        }
    }

    fn gated_grants() -> (Arc<GatedProvider>, Arc<ProtectedResourceGrants>) {
        let provider = Arc::new(GatedProvider {
            gate: tokio::sync::Semaphore::new(0),
            requests: AtomicU64::new(0),
        });
        let grants = Arc::new(ProtectedResourceGrants::new(Arc::new(ApprovalBroker::new(
            Some(provider.clone()),
        ))));
        (provider, grants)
    }

    fn ask_history(
        grants: &Arc<ProtectedResourceGrants>,
        context: &Arc<crate::session_authorization::EffectiveAuthorizationContext>,
        caller: &DispatchIdentity,
    ) -> impl std::future::Future<Output = Result<Option<ResourceGrant>, ConsentError>> {
        let grants = grants.clone();
        let context = context.clone();
        let caller = caller.clone();
        async move {
            grants
                .authorize(
                    &context,
                    "computer_history",
                    RiskClass::R2,
                    &caller,
                    serde_json::json!({"kind": "history"}),
                    "Read history",
                    Duration::from_secs(60),
                    Duration::from_secs(120),
                )
                .await
        }
    }

    /// Start (or revive) `session`'s lifecycle episode, owned by itself.
    fn start_episode(session: &str) -> bool {
        crate::session::activate_or_revive_session_for_owner(
            session,
            Some("label"),
            session,
            false,
            crate::session::SessionTransport::McpStdio,
            crate::session::SessionClientKind::Mcp,
            None,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn a_prompt_accepted_after_its_episode_ended_grants_nothing() {
        let (provider, grants) = gated_grants();
        let context = authorization_context(PermissionMode::Standard);
        let caller = identity(&context, "public-accepted-after-end");
        let session = caller.lifecycle().unwrap().to_owned();
        assert!(!start_episode(&session));

        let pending = tokio::spawn(ask_history(&grants, &context, &caller));
        while provider.requests.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        // The episode ends while its prompt is open, then the person accepts.
        assert!(crate::session::end_session_for_owner(&session, &session));
        provider.gate.add_permits(1);
        assert_eq!(pending.await.unwrap().unwrap_err(), ConsentError::Canceled);

        // The label's next episode is asked again instead of reusing it.
        assert!(start_episode(&session));
        provider.gate.add_permits(1);
        let next = ask_history(&grants, &context, &caller)
            .await
            .unwrap()
            .expect("a fresh approval");
        assert!(next.is_live());
        assert_eq!(provider.requests.load(Ordering::SeqCst), 2);
        crate::session::end_session(&session);
        crate::session::forget_ended_sessions_with_prefix(&session);
    }

    #[tokio::test]
    async fn a_prompt_queued_behind_another_while_its_episode_ends_grants_nothing() {
        let (provider, grants) = gated_grants();
        let context = authorization_context(PermissionMode::Standard);
        let other_caller = identity(&context, "public-queued-other");
        let caller = identity(&context, "public-queued");
        let other = other_caller.lifecycle().unwrap().to_owned();
        let session = caller.lifecycle().unwrap().to_owned();
        assert!(!start_episode(&other));
        assert!(!start_episode(&session));

        // Another session's prompt holds admission; this call waits behind it.
        let first = tokio::spawn(ask_history(&grants, &context, &other_caller));
        while provider.requests.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        let queued = tokio::spawn(ask_history(&grants, &context, &caller));
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert!(crate::session::end_session_for_owner(&session, &session));
        provider.gate.add_permits(1);
        assert!(first.await.unwrap().unwrap().is_some());
        // It is canceled when its turn comes, without asking anyone.
        assert_eq!(queued.await.unwrap().unwrap_err(), ConsentError::Canceled);
        assert_eq!(provider.requests.load(Ordering::SeqCst), 1);

        // Its next episode is asked again.
        assert!(start_episode(&session));
        provider.gate.add_permits(1);
        assert!(ask_history(&grants, &context, &caller)
            .await
            .unwrap()
            .is_some());
        assert_eq!(provider.requests.load(Ordering::SeqCst), 2);
        for session in [&other, &session] {
            crate::session::end_session(session);
            crate::session::forget_ended_sessions_with_prefix(session);
        }
    }

    #[tokio::test]
    async fn an_approval_for_an_already_ended_episode_covers_one_call() {
        let provider = provider(ConsentAction::Accept);
        let grants =
            ProtectedResourceGrants::new(Arc::new(ApprovalBroker::new(Some(provider.clone()))));
        let context = authorization_context(PermissionMode::Standard);
        let caller = identity(&context, "public-ended-before-consent");
        let session = caller.lifecycle().unwrap().to_owned();
        assert!(!start_episode(&session));
        assert!(crate::session::end_session_for_owner(&session, &session));
        for _ in 0..2 {
            assert!(grants
                .authorize(
                    &context,
                    "computer_history",
                    RiskClass::R2,
                    &caller,
                    serde_json::json!({"kind": "history"}),
                    "Read history",
                    Duration::from_secs(60),
                    Duration::from_secs(120),
                )
                .await
                .unwrap()
                .is_some());
        }
        assert_eq!(provider.requests.load(Ordering::SeqCst), 2);
        crate::session::forget_ended_sessions_with_prefix(&session);
    }

    #[tokio::test]
    async fn a_grant_is_reused_within_its_episode_only() {
        let provider = provider(ConsentAction::Accept);
        let grants =
            ProtectedResourceGrants::new(Arc::new(ApprovalBroker::new(Some(provider.clone()))));
        let context = authorization_context(PermissionMode::Standard);
        let caller = identity(&context, "public-episode-reuse");
        let session = caller.lifecycle().unwrap().to_owned();
        let ask = || {
            grants.authorize(
                &context,
                "computer_history",
                RiskClass::R2,
                &caller,
                serde_json::json!({"kind": "history"}),
                "Read history",
                Duration::from_secs(60),
                Duration::from_secs(120),
            )
        };
        assert!(!start_episode(&session));
        assert!(ask().await.unwrap().is_some());
        assert!(ask().await.unwrap().is_some());
        assert_eq!(provider.requests.load(Ordering::SeqCst), 1);

        // A new episode never finds the old one's grant, even one the
        // session-end hook did not revoke.
        assert!(crate::session::end_session_for_owner(&session, &session));
        assert!(start_episode(&session));
        assert!(ask().await.unwrap().is_some());
        assert_eq!(provider.requests.load(Ordering::SeqCst), 2);
        crate::session::end_session(&session);
        crate::session::forget_ended_sessions_with_prefix(&session);
    }

    #[tokio::test]
    async fn grant_keys_resolve_from_the_dispatch_identity() {
        let provider = provider(ConsentAction::Accept);
        let grants =
            ProtectedResourceGrants::new(Arc::new(ApprovalBroker::new(Some(provider.clone()))));
        let context = authorization_context(PermissionMode::Standard);
        let authorize = |identity: DispatchIdentity| {
            let grants = &grants;
            let context = context.clone();
            async move {
                grants
                    .authorize(
                        &context,
                        "computer_history",
                        RiskClass::R2,
                        &identity,
                        serde_json::json!({"scope": "history"}),
                        "Read Computer History",
                        Duration::from_secs(30),
                        Duration::from_secs(60),
                    )
                    .await
                    .unwrap()
                    .expect("standard history access needs a grant")
            }
        };
        let a_over_one = identity_over(&context, "a", Some("transport-1"));
        let a_over_two = identity_over(&context, "a", Some("transport-2"));
        let b_over_one = identity_over(&context, "b", Some("transport-1"));

        let first = authorize(a_over_one.clone()).await;
        authorize(a_over_one.clone()).await;
        assert_eq!(provider.requests.load(Ordering::SeqCst), 1, "reused");
        // Another transport or another session is a different identity, so
        // it is asked again rather than inheriting the grant.
        authorize(a_over_two.clone()).await;
        authorize(b_over_one.clone()).await;
        assert_eq!(provider.requests.load(Ordering::SeqCst), 3);

        // Ending a session revokes every grant its lifecycle id holds, and
        // only those. A transport id is not a session end.
        assert!(grants
            .revoke_session(a_over_one.transport().unwrap())
            .is_empty());
        let revoked = grants.revoke_session(a_over_one.lifecycle().unwrap());
        assert_eq!(revoked.len(), 2);
        assert!(!first.is_live());
        authorize(b_over_one).await;
        assert_eq!(provider.requests.load(Ordering::SeqCst), 3, "b kept");
        authorize(a_over_one).await;
        assert_eq!(provider.requests.load(Ordering::SeqCst), 4, "a re-asked");
    }

    #[tokio::test]
    async fn reserved_argument_keys_cannot_select_another_sessions_grant() {
        let provider = provider(ConsentAction::Accept);
        let grants =
            ProtectedResourceGrants::new(Arc::new(ApprovalBroker::new(Some(provider.clone()))));
        let context = authorization_context(PermissionMode::Standard);
        let victim = identity_over(&context, "victim", Some("victim-transport"));
        grants
            .authorize(
                &context,
                "computer_history",
                RiskClass::R2,
                &victim,
                serde_json::json!({"scope": "history"}),
                "Read Computer History",
                Duration::from_secs(30),
                Duration::from_secs(60),
            )
            .await
            .unwrap();
        // A caller that names the victim's private ids in reserved keys still
        // resolves to its own identity, which holds no grant.
        let forged = DispatchIdentity::resolve(
            crate::dispatch_identity::RuntimeScope::new(context.runtime_scope_key()),
            None,
            None,
            &serde_json::json!({
                "session": "attacker",
                "_session_id": victim.lifecycle().unwrap(),
                "_transport_session_id": victim.transport().unwrap(),
                "_public_session_label": "victim",
            }),
            true,
        );
        assert_ne!(forged.lifecycle(), victim.lifecycle());
        grants
            .authorize(
                &context,
                "computer_history",
                RiskClass::R2,
                &forged,
                serde_json::json!({"scope": "history"}),
                "Read Computer History",
                Duration::from_secs(30),
                Duration::from_secs(60),
            )
            .await
            .unwrap();
        assert_eq!(provider.requests.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn exact_accept_creates_a_revocable_grant() {
        let provider = provider(ConsentAction::Accept);
        let broker = ApprovalBroker::new(Some(provider.clone()));
        let grant = broker.approve(&request(&broker)).await.unwrap();
        assert!(grant.is_live());
        broker.revoke(&grant).await;
        assert!(!grant.is_live());
    }

    #[tokio::test]
    async fn missing_provider_fails_closed() {
        let broker = ApprovalBroker::unavailable();
        assert_eq!(
            broker.approve(&request(&broker)).await.unwrap_err(),
            ConsentError::Unavailable
        );
    }

    #[tokio::test]
    async fn forged_digest_never_activates_a_grant() {
        let fake = FakeProvider {
            action: ConsentAction::Accept,
            replace_digest: true,
            requests: AtomicU64::new(0),
        };
        let broker = ApprovalBroker::new(Some(Arc::new(fake)));
        assert_eq!(
            broker.approve(&request(&broker)).await.unwrap_err(),
            ConsentError::DigestMismatch
        );
    }
}

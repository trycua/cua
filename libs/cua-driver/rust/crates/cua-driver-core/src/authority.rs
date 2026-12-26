// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The one process-wide authority over who may act, and in which session.
//!
//! [`Authority`] holds two things. [`CompiledPolicy`] is everything the
//! launcher approved: it is read and validated once and never changes, so
//! every tool call reads it without a lock. [`SessionTable`] is everything
//! that changes: session episodes, their callbacks, the process authorization
//! registry, and the contexts trusted hosts delegated. One lock guards it, so
//! an admission, an end, and a revocation are always ordered against each
//! other.
//!
//! No callback ever runs under that lock. A callback may read session state,
//! and dropping one may release what it captured.
//!
//! One tool call passes through here in this order:
//! 1. [`check_context`] refuses a suspended runtime or a spent context.
//! 2. [`crate::authorization::authorize_tool_call_with_context`] applies the
//!    compiled policy and the context's capability manifest.
//! 3. [`enter_call`] admits the call into its session and returns a
//!    [`CallLease`]. An end waits for every lease, and dropping the last one
//!    completes it.

use std::collections::BTreeSet;
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};

use crate::authorization::{configured_mode, env_flag, PermissionMode, DISABLE_UNRESTRICTED_ENV};
use crate::dispatch_identity::DispatchIdentity;
use crate::policy::{load_configured_layer, ConfiguredLayer};
use crate::session::{begin_call, DispatchRefusal, SessionClaim, SessionTable};
use crate::session_authorization::{
    AuthorizationClock, AuthorizationPhase, EffectiveAuthorizationContext,
};
use crate::session_manifest::{
    load_configured_manifest, SessionManifest, CAPABILITY_MANIFEST_APPROVED_ENV,
};

pub use crate::session::CallLease;

struct Authority {
    policy: OnceLock<CompiledPolicy>,
    sessions: Mutex<SessionTable>,
    /// Signalled when [`SessionTable::reviving`] clears.
    revived: Condvar,
}

static AUTHORITY: LazyLock<Authority> = LazyLock::new(|| Authority {
    policy: OnceLock::new(),
    sessions: Mutex::default(),
    revived: Condvar::new(),
});

/// The immutable authorization inputs of this process. Each keeps its own
/// load error, so a broken policy file is reported as that and not as a
/// broken permission mode.
pub(crate) struct CompiledPolicy {
    /// The mode, and whether the launcher chose it or it is the default.
    pub(crate) mode: Result<PermissionMode, String>,
    pub(crate) mode_configured: bool,
    pub(crate) unrestricted_disabled: bool,
    /// The administrator's ceiling, then the user's policy inside it.
    pub(crate) managed: ConfiguredLayer,
    pub(crate) user: ConfiguredLayer,
    pub(crate) manifest: Result<Option<Arc<SessionManifest>>, String>,
    pub(crate) manifest_approved: bool,
    /// The one clock every context built from `manifest` shares. It starts
    /// with the first of them.
    pub(crate) manifest_clock: OnceLock<Arc<AuthorizationClock>>,
    pub(crate) launch_grants: BTreeSet<String>,
}

impl CompiledPolicy {
    fn compile(launch_grants: BTreeSet<String>) -> Self {
        let (mode_configured, mode) = configured_mode();
        Self {
            mode,
            mode_configured,
            unrestricted_disabled: env_flag(DISABLE_UNRESTRICTED_ENV),
            managed: load_configured_layer(crate::policy::MANAGED_POLICY_FILE_ENV),
            user: load_configured_layer(crate::policy::POLICY_FILE_ENV),
            manifest: load_configured_manifest().map(|manifest| manifest.map(Arc::new)),
            manifest_approved: env_flag(CAPABILITY_MANIFEST_APPROVED_ENV),
            manifest_clock: OnceLock::new(),
            launch_grants,
        }
    }
}

/// The process policy, compiled from the trusted launch configuration by the
/// first caller.
pub(crate) fn compiled_policy() -> &'static CompiledPolicy {
    AUTHORITY
        .policy
        .get_or_init(|| CompiledPolicy::compile(BTreeSet::new()))
}

/// Compile the process policy with the launcher's grants. Fails once anything
/// has read the policy: a grant can never join a policy already in force.
pub(crate) fn compile_policy_with(launch_grants: BTreeSet<String>) -> Result<(), String> {
    AUTHORITY
        .policy
        .set(CompiledPolicy::compile(launch_grants))
        .map_err(|_| "launch grants were already configured".to_owned())
}

pub(crate) fn sessions() -> MutexGuard<'static, SessionTable> {
    AUTHORITY
        .sessions
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// The session table once no revive callback is running. Every end takes it
/// this way, so the cleanup of an end that races a revival cannot be followed
/// by that revival's late callback.
pub(crate) fn settled_sessions() -> MutexGuard<'static, SessionTable> {
    AUTHORITY
        .revived
        .wait_while(sessions(), |table| table.reviving)
        .unwrap_or_else(PoisonError::into_inner)
}

/// Holds off every end while revive callbacks run; see [`settled_sessions`].
pub(crate) struct Revival(());

impl Revival {
    pub(crate) fn begin(mut table: MutexGuard<'static, SessionTable>) -> Self {
        table.reviving = true;
        Self(())
    }
}

impl Drop for Revival {
    fn drop(&mut self) {
        sessions().reviving = false;
        AUTHORITY.revived.notify_all();
    }
}

/// Why a call may not run now, whatever it asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallRefusal {
    /// The context's idle, expiry, or revocation clock has run out.
    Phase(AuthorizationPhase),
    Session(DispatchRefusal),
    /// A session-requiring call reached admission without an identity.
    NoSession,
}

/// Refuse a call whose runtime was suspended or whose context is spent. Runs
/// before any lifecycle work, so `start_session` cannot revive an episode
/// that every later call would be denied in.
pub(crate) fn check_context(context: &EffectiveAuthorizationContext) -> Result<(), CallRefusal> {
    if sessions().is_suspended(context.runtime_scope().key()) {
        return Err(CallRefusal::Session(DispatchRefusal::Suspended));
    }
    match context.phase() {
        AuthorizationPhase::Active { .. } => Ok(()),
        spent => Err(CallRefusal::Phase(spent)),
    }
}

/// Admit one authorized call into its session: start, resume, or recreate the
/// episode and count the call in flight, all in one critical section that
/// also sees any suspension or end.
pub(crate) fn enter_call(
    identity: &DispatchIdentity,
    context: &EffectiveAuthorizationContext,
) -> Result<CallLease, CallRefusal> {
    let (Some(session), Some(owner)) = (identity.lifecycle(), identity.owner()) else {
        return Err(CallRefusal::NoSession);
    };
    begin_call(&SessionClaim::new(
        session,
        identity.public_label(),
        owner,
        context.lifecycle_idle_ttl_override(),
    ))
    .map_err(CallRefusal::Session)
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::restrictions::{PermissionMode, Restrictions};
use std::{collections::HashSet, sync::Arc, time::Duration};
#[derive(Clone)]
pub struct SessionModeCeiling {
    pub modes: HashSet<PermissionMode>,
    pub ttl: Duration,
    pub idle: Duration,
}
impl SessionModeCeiling {
    pub fn for_trusted_sessions(
        allowed: impl IntoIterator<Item = PermissionMode>,
        acknowledged: bool,
        ttl: Duration,
        idle: Duration,
    ) -> Result<Self, String> {
        let modes: HashSet<_> = allowed.into_iter().collect();
        if modes.is_empty() || idle.is_zero() || idle > ttl {
            return Err("invalid mode or session TTL ceiling".into());
        }
        if modes.contains(&PermissionMode::Unrestricted)
            && (!acknowledged
                || crate::restrictions::env_flag(crate::restrictions::DISABLE_UNRESTRICTED_ENV))
        {
            return Err(
                "unrestricted runtime ceiling requires trusted launch-time acknowledgement".into(),
            );
        }
        Ok(Self { modes, ttl, idle })
    }
}
/// What a trusted host asks for when it delegates one session.
pub struct DelegatedSessionRequest {
    pub public_session: String,
    pub transport_session: String,
    pub mode: PermissionMode,
    pub ttl: Duration,
    pub idle_ttl: Duration,
    pub capability_manifest: Option<Arc<Restrictions>>,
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

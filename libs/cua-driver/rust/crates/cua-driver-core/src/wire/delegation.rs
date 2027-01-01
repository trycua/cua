// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::Policy;

/// A trusted host binds this policy to one transport and public label.
#[derive(Debug, Clone)]
pub struct DelegatedSessionRequest {
    pub public_session: String,
    pub transport_session: String,
    pub policy: Policy,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SessionAuthorizationError {
    #[error("the owning runtime is not accepting new sessions")]
    RuntimeUnavailable,
    #[error("the public or transport session is already bound to a live authorization context")]
    SessionAlreadyBound,
}

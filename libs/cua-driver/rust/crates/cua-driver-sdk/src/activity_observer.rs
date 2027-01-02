// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Optional content-free activity callbacks for embedding hosts.

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum DriverActivityKind {
    ActionSucceeded,
    /// Refused with a code, by the driver or by the host's policy.
    ActionRefused,
    ActionFailed,
    SessionStarted,
    SessionEnded,
}

/// What one call came to. It never carries arguments, page text, paths, typed
/// input, images, or raw resource identities.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct DriverActivityEvent {
    pub kind: DriverActivityKind,
    pub unix_ms: u64,
    pub tool_name: String,
    pub public_session: Option<String>,
    pub refusal_code: Option<String>,
}

/// Optional observer implemented by trusted embedding-host code.
///
/// It hears about calls after they end and cannot change them; a host that
/// decides implements `DriverPolicyHook`. Return quickly.
#[uniffi::export(with_foreign)]
pub trait DriverActivityObserver: Send + Sync {
    fn on_activity(&self, event: DriverActivityEvent);
}

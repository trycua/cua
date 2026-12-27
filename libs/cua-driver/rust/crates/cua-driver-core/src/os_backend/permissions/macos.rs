// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use serde::{Deserialize, Serialize};

/// Which applications the process may control through Accessibility.
///
/// Before macOS 27.3 trust is binary: [`Self::AllApps`] or [`Self::None`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessibilityScope {
    /// Trusted to control all applications (or macOS < 27.3 where trust is global).
    AllApps,
    /// macOS 27.3+: `AXIsProcessTrusted()` is `true`, but the process is not
    /// trusted for all applications (`kAXTrustedCheckTargetAllApplications` is
    /// `false`). Only user-selected applications are allowed; unapproved apps
    /// refuse requests with `kAXErrorAPIDisabled` or prompt under "Ask First".
    PerApp,
    /// Not trusted for any application.
    None,
}

impl AccessibilityScope {
    /// True when at least some Accessibility trust is active (`AllApps` or `PerApp`).
    pub const fn is_granted(self) -> bool {
        !matches!(self, Self::None)
    }

    /// Stable wire string matching serde's `snake_case` representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AllApps => "all_apps",
            Self::PerApp => "per_app",
            Self::None => "none",
        }
    }
}

/// What a live capture showed. Only a trusted setup call takes one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectCapture {
    NotChecked,
    BlockedByScreenRecording,
    Ready,
    Unavailable,
    TimedOut,
    Failed,
}

/// A past probe that captured as this bundle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DirectCaptureVerification {
    pub source: String,
    pub verified_at: String,
    pub bundle_id: String,
}

/// Why that evidence could not be kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvidenceFault {
    /// The product identity or the home directory is unknown.
    NoStore,
    Store(String),
}

/// Whose TCC grants the process uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TccIdentity {
    /// The app that embeds the driver, or the SDK host it runs in.
    Host { bundle_id: String, embedded: bool },
    /// Its own responsible process, running from a CuaDriver app bundle.
    DriverDaemon(&'static str),
    /// Its own responsible process, running outside any CuaDriver bundle.
    OwnExecutable,
    /// macOS charges another process: the app that started this one.
    ResponsibleApp(i32),
    /// macOS did not report the responsible process.
    Unknown,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TccSource {
    pub identity: TccIdentity,
    pub pid: i32,
    pub parent_pid: i32,
    pub responsible_pid: Option<i32>,
    pub responsible_executable: Option<String>,
    pub responsible_bundle_id: Option<String>,
    pub executable: String,
    /// The CuaDriver bundle the executable is in.
    pub bundle_id: Option<&'static str>,
    pub disclaimed: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MacPermissions {
    pub accessibility: AccessibilityScope,
    pub screen_recording: bool,
    pub input_monitoring: bool,
    /// `None` when macOS does not say.
    pub secure_event_input: Option<bool>,
    pub direct_capture: DirectCapture,
    pub verification: Result<Option<DirectCaptureVerification>, EvidenceFault>,
    pub source: TccSource,
}

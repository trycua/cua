// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What `check_permissions` says of the grants macOS reports.

use cua_driver_core::os_backend::PermissionReport;
use serde::{Deserialize, Serialize};

const PER_APP: &str = "\nℹ️  Accessibility is scoped to selected apps only \
    (Choose Apps under System & App Protection Override). Unselected apps will refuse \
    accessibility requests, and selected apps set to Ask First still require your approval.";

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

/// The object a client reads beside the message.
#[derive(Serialize)]
struct Facts<'a> {
    accessibility: bool,
    accessibility_scope: AccessibilityScope,
    screen_recording: bool,
    input_monitoring: bool,
    secure_event_input_enabled: Option<bool>,
    screen_recording_capturable: Option<bool>,
    direct_capture_status: &'static str,
    direct_capture_error: Option<CodedError<'a>>,
    source: SourceFacts<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    direct_capture_verification: Option<&'a DirectCaptureVerification>,
    #[serde(skip_serializing_if = "Option::is_none")]
    direct_capture_verification_error: Option<CodedError<'a>>,
}

#[derive(Serialize)]
struct CodedError<'a> {
    code: &'static str,
    message: &'a str,
}

#[derive(Serialize)]
struct SourceFacts<'a> {
    attribution: &'static str,
    pid: i32,
    parent_pid: i32,
    responsible_pid: Option<i32>,
    responsible_executable: Option<&'a str>,
    responsible_bundle_id: Option<&'a str>,
    executable: &'a str,
    disclaim_env: bool,
    note: String,
    #[serde(flatten)]
    bundle: BundleFacts<'a>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum BundleFacts<'a> {
    Host {
        host_bundle_id: &'a str,
        embedded: bool,
        direct_runtime: bool,
    },
    Driver {
        bundle_id: Option<&'static str>,
    },
}

pub(super) fn report(found: MacPermissions) -> PermissionReport {
    let mut text = format!(
        "{}\n{} Screen Recording: {}granted.",
        match found.accessibility {
            AccessibilityScope::AllApps => "✅ Accessibility: granted.",
            AccessibilityScope::PerApp => "✅ Accessibility: granted (per-app only).",
            AccessibilityScope::None => "❌ Accessibility: NOT granted.",
        },
        if found.screen_recording { "✅" } else { "❌" },
        if found.screen_recording { "" } else { "NOT " },
    );
    if found.accessibility == AccessibilityScope::PerApp {
        text.push_str(PER_APP);
    }
    text.push_str(if found.input_monitoring {
        "\n✅ Input Monitoring: granted."
    } else {
        "\nℹ️  Input Monitoring: not granted (optional, not used for sending input)."
    });
    text.push_str(match found.secure_event_input {
        Some(false) => "\nSecure Event Input: inactive.",
        Some(true) => {
            "\nℹ️  Secure Event Input: active. macOS hides key presses from event listeners; \
             the driver still sends keys."
        }
        None => "\nℹ️  Secure Event Input: unknown.",
    });
    // A failed probe beside a granted preflight is the tell of a wrong one.
    text.push_str(match (&found.verification, found.direct_capture) {
        (Err(_), _) => "\n⚠️  Direct-capture verification evidence could not be updated.",
        (_, DirectCapture::Unavailable) => {
            "\n⚠️  Screen Recording reads granted but a live capture probe failed — \
             the grant likely belongs to a different process, not this one."
        }
        (_, DirectCapture::TimedOut) => {
            "\n⚠️  The direct ScreenCaptureKit readiness probe timed out; the permission \
             check returned without waiting indefinitely."
        }
        (_, DirectCapture::Failed) => {
            "\n⚠️  The direct ScreenCaptureKit readiness probe failed; see \
             direct_capture_error for the bounded failure code."
        }
        (_, DirectCapture::NotChecked) => {
            "\nℹ️  Direct ScreenCaptureKit readiness was not probed because this is a \
             staged or read-only check. Run `cua-driver permissions grant` to request \
             and verify direct capture explicitly."
        }
        (_, DirectCapture::Ready | DirectCapture::BlockedByScreenRecording) => "",
    });
    text.push_str(match found.source.identity {
        TccIdentity::Host { .. } => {
            "\nℹ️  Embedded mode: status reflects the HOST app's TCC grant. \
             If a permission is missing, the host must request it — the \
             driver will not prompt."
        }
        TccIdentity::DriverDaemon(_) => "",
        _ => {
            "\nℹ️  Status reflects the launching app's TCC identity, not the CuaDriver \
             daemon (com.trycua.driver). See `source` for details."
        }
    });
    let (capturable, status, error) = direct_capture(found.direct_capture);
    let verification_error = found.verification.as_ref().err().map(|fault| match fault {
        EvidenceFault::NoStore => CodedError {
            code: "direct_capture_verification_store_unavailable",
            message: "the installed product identity or user home directory is unavailable",
        },
        EvidenceFault::Store(why) => CodedError {
            code: "direct_capture_verification_store_failed",
            message: why,
        },
    });
    let facts = Facts {
        accessibility: found.accessibility.is_granted(),
        accessibility_scope: found.accessibility,
        screen_recording: found.screen_recording,
        input_monitoring: found.input_monitoring,
        secure_event_input_enabled: found.secure_event_input,
        screen_recording_capturable: capturable,
        direct_capture_status: status,
        direct_capture_error: error,
        source: source(&found.source),
        direct_capture_verification: found.verification.as_ref().ok().and_then(Option::as_ref),
        direct_capture_verification_error: verification_error,
    };
    PermissionReport::new(text, facts)
}

fn direct_capture(
    found: DirectCapture,
) -> (Option<bool>, &'static str, Option<CodedError<'static>>) {
    let error = |code, message| Some(CodedError { code, message });
    match found {
        DirectCapture::NotChecked => (None, "not_checked", None),
        DirectCapture::BlockedByScreenRecording => (None, "blocked_by_screen_recording", None),
        DirectCapture::Ready => (Some(true), "ready", None),
        DirectCapture::Unavailable => (Some(false), "unavailable", None),
        DirectCapture::TimedOut => (
            None,
            "timed_out",
            error(
                "direct_capture_probe_timed_out",
                "The ScreenCaptureKit capability probe did not complete within 10 seconds.",
            ),
        ),
        DirectCapture::Failed => (
            None,
            "probe_failed",
            error(
                "direct_capture_probe_failed",
                "The ScreenCaptureKit capability probe could not complete.",
            ),
        ),
    }
}

fn source(found: &TccSource) -> SourceFacts<'_> {
    SourceFacts {
        attribution: match found.identity {
            TccIdentity::Host { .. } => "host",
            TccIdentity::DriverDaemon(_) => "driver-daemon",
            _ => "caller",
        },
        pid: found.pid,
        parent_pid: found.parent_pid,
        responsible_pid: found.responsible_pid,
        responsible_executable: found.responsible_executable.as_deref(),
        responsible_bundle_id: found.responsible_bundle_id.as_deref(),
        executable: &found.executable,
        disclaim_env: found.disclaimed,
        note: note(found),
        bundle: match &found.identity {
            TccIdentity::Host {
                bundle_id,
                embedded,
            } => BundleFacts::Host {
                host_bundle_id: bundle_id,
                embedded: *embedded,
                direct_runtime: !embedded,
            },
            _ => BundleFacts::Driver {
                bundle_id: found.bundle_id,
            },
        },
    }
}

fn note(found: &TccSource) -> String {
    match &found.identity {
        TccIdentity::Host { .. } => "Embedded mode: these booleans reflect the HOST app's TCC \
             grant (the driver is a child in the host's responsibility chain). No separate \
             driver grant exists or is needed. If a permission is NOT granted, the host app must \
             request it — the driver never raises its own prompt."
            .into(),
        TccIdentity::DriverDaemon(bundle) => format!(
            "These booleans reflect the CuaDriver daemon's own TCC identity ({bundle}) because \
             this process is its own responsible process."
        ),
        TccIdentity::ResponsibleApp(_) => {
            let app = found.responsible_bundle_id.as_deref();
            let app = app.or(found.responsible_executable.as_deref());
            format!(
                "These booleans reflect the TCC grants of {}, the app macOS holds responsible \
                 for this process because it started it, NOT an installed CuaDriver app bundle. \
                 Tool calls on this daemon use these grants. To use CuaDriver's own grants \
                 instead, run `cua-driver stop`, then `cua-driver permissions grant`.",
                app.unwrap_or("the app that started it")
            )
        }
        TccIdentity::OwnExecutable => format!(
            "These booleans reflect the TCC grants of this executable ({}), NOT an installed \
             CuaDriver app bundle. To grant for the driver, run `cua-driver permissions grant`.",
            found.executable
        ),
        TccIdentity::Unknown => "macOS did not report which process is responsible for this one, \
             so these booleans may belong to the app that launched it (e.g. your terminal/IDE), \
             NOT an installed CuaDriver app bundle. To grant for the driver, run `cua-driver \
             permissions grant`."
            .into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::protocol::ToolResult;
    use serde_json::Value;

    fn found(identity: TccIdentity) -> MacPermissions {
        MacPermissions {
            accessibility: AccessibilityScope::PerApp,
            screen_recording: true,
            input_monitoring: false,
            secure_event_input: Some(true),
            direct_capture: DirectCapture::TimedOut,
            verification: Ok(None),
            source: TccSource {
                identity,
                pid: 500,
                parent_pid: 1,
                responsible_pid: Some(42),
                responsible_executable: None,
                responsible_bundle_id: Some("com.example.host".into()),
                executable: "/usr/local/bin/cua-driver".into(),
                bundle_id: None,
                disclaimed: false,
            },
        }
    }

    fn published(found: MacPermissions) -> (String, Value) {
        let shown = serde_json::to_value(ToolResult::from(report(found))).unwrap();
        let text = shown["content"][0]["text"].as_str().unwrap().to_owned();
        (text, shown["structuredContent"].clone())
    }

    #[test]
    fn the_report_says_whose_grants_these_are() {
        let (text, facts) = published(found(TccIdentity::ResponsibleApp(42)));
        assert!(text.contains("granted (per-app only)"), "{text}");
        assert!(text.contains("System & App Protection Override"), "{text}");
        assert!(text.contains("launching app's TCC identity"), "{text}");
        assert_eq!(facts["accessibility"], true);
        assert_eq!(facts["accessibility_scope"], "per_app");
        assert_eq!(facts["source"]["attribution"], "caller");
        let note = facts["source"]["note"].as_str().unwrap();
        assert!(
            note.contains("com.example.host") && note.contains("cua-driver stop"),
            "{note}"
        );

        let (_, facts) = published(found(TccIdentity::OwnExecutable));
        let note = facts["source"]["note"].as_str().unwrap();
        assert!(note.contains("/usr/local/bin/cua-driver"), "{note}");

        let bundle_id = "com.example.runtime".to_owned();
        let (_, facts) = published(found(TccIdentity::Host {
            bundle_id,
            embedded: false,
        }));
        assert_eq!(facts["source"]["attribution"], "host");
        assert_eq!(facts["source"]["host_bundle_id"], "com.example.runtime");
        assert_eq!(facts["source"]["direct_runtime"], true);
    }

    #[test]
    fn a_probe_that_did_not_answer_has_a_code_and_no_verdict() {
        let mut timed_out = found(TccIdentity::DriverDaemon("com.trycua.driver"));
        let (_, facts) = published(timed_out.clone());
        assert!(facts["screen_recording_capturable"].is_null());
        assert_eq!(facts["direct_capture_status"], "timed_out");
        assert_eq!(
            facts["direct_capture_error"]["code"],
            "direct_capture_probe_timed_out"
        );
        timed_out.verification = Err(EvidenceFault::NoStore);
        let (_, facts) = published(timed_out);
        assert_eq!(
            facts["direct_capture_verification_error"]["code"],
            "direct_capture_verification_store_unavailable"
        );
    }
}

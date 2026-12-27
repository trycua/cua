// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS `health_report` provider.
//!
//! Implements [`HealthCheckProvider`] for darwin. Reuses the existing
//! TCC plumbing in `crate::permissions::status` rather than
//! re-implementing it — the goal of the tool is one stable diagnostic
//! call, not duplicate health logic.
//!
//! Schema contract + filter / rollup logic lives in
//! `cua_driver_core::health_report`. This file owns the platform
//! probes only.

use async_trait::async_trait;
use cua_driver_core::health_report::{
    CaptureReadiness, CheckData, CheckEntry, HealthCheckProvider, NAME_AX_CAPABILITY,
    NAME_BINARY_VERSION, NAME_BUNDLE_IDENTITY, NAME_PLATFORM_SUPPORTED,
    NAME_SCREEN_CAPTURE_CAPABILITY, NAME_SECURE_EVENT_INPUT, NAME_SESSION_ACTIVE,
    NAME_TCC_ACCESSIBILITY, NAME_TCC_INPUT_MONITORING, NAME_TCC_SCREEN_RECORDING,
    NAME_WINDOWSERVER_CONNECTION,
};

use crate::input::diagnostics::secure_event_input_enabled;
use crate::permissions::status::{
    accessibility_scope, input_monitoring_granted, screen_recording_granted,
};
use cua_driver_core::os_backend::AccessibilityScope;

const WINDOWSERVER_INVALID_HINT: &str = "This daemon runs without its own app-bundle identity (a bare `cua-driver serve`), so macOS gives it no valid WindowServer connection and every no-raise focus step fails. Run the app-bundle daemon: `cua-driver permissions grant`.";

/// macOS run order, in the order consumers see them reflected back in
/// `report.checks[]`. Matches the Swift PR #1905 contract.
pub const MACOS_CHECK_NAMES: &[&str] = &[
    NAME_BINARY_VERSION,
    NAME_PLATFORM_SUPPORTED,
    NAME_SESSION_ACTIVE,
    NAME_BUNDLE_IDENTITY,
    NAME_TCC_ACCESSIBILITY,
    NAME_TCC_SCREEN_RECORDING,
    NAME_AX_CAPABILITY,
    NAME_SCREEN_CAPTURE_CAPABILITY,
    NAME_WINDOWSERVER_CONNECTION,
    NAME_TCC_INPUT_MONITORING,
    NAME_SECURE_EVENT_INPUT,
];

/// The canonical bundle identifier whose TCC grants matter for the
/// daemon. The `bundle_identity` check passes when the running process
/// reports this id.
pub const CANONICAL_BUNDLE_ID: &str = "com.trycua.driver";

pub struct MacosHealthProvider;

#[async_trait]
impl HealthCheckProvider for MacosHealthProvider {
    fn platform(&self) -> &'static str {
        "darwin"
    }

    fn check_names(&self) -> &'static [&'static str] {
        MACOS_CHECK_NAMES
    }

    async fn run_check(&self, name: &str) -> CheckEntry {
        match name {
            NAME_BINARY_VERSION => CheckEntry::binary_version(),
            NAME_PLATFORM_SUPPORTED => check_platform_supported(),
            NAME_SESSION_ACTIVE => CheckEntry::session_active(),
            NAME_BUNDLE_IDENTITY => check_bundle_identity(),
            NAME_TCC_ACCESSIBILITY => check_tcc_accessibility(),
            NAME_TCC_SCREEN_RECORDING => check_tcc_screen_recording(),
            NAME_AX_CAPABILITY => check_ax_capability(),
            NAME_SCREEN_CAPTURE_CAPABILITY => check_screen_capture_capability(),
            NAME_WINDOWSERVER_CONNECTION => check_windowserver_connection(),
            NAME_TCC_INPUT_MONITORING => input_monitoring_check(input_monitoring_granted()),
            NAME_SECURE_EVENT_INPUT => secure_event_input_check(secure_event_input_enabled()),
            // Defensive: the dispatcher only forwards names in
            // `check_names()`, so this branch should be unreachable.
            other => CheckEntry::skip(
                other.to_owned(),
                "Unknown check name (not implemented on this platform).",
            ),
        }
    }

    fn capture_readiness(&self) -> Option<CaptureReadiness> {
        Some(crate::capture::capture_readiness())
    }
}

// ── Individual checks ────────────────────────────────────────────────────────

/// True when this daemon is neither embedded in a host app nor running from
/// inside an app bundle: a bare binary relaunches itself disclaimed, as its
/// own responsible process with no usable WindowServer connection (CUA-1777).
/// Any `.app/Contents/MacOS/` executable counts as bundled: CuaDriver.app and
/// hosts that link the driver in-process, such as Cua Spacesd.app (the macOS
/// Space image's daemon). A real invalid connection is still caught by the
/// runtime 1002 detector, which `windowserver_connection_entry` checks first.
pub fn is_unbundled(embedded: bool, exe_path: &str) -> bool {
    !embedded && !exe_path.contains(".app/Contents/MacOS/")
}

fn check_windowserver_connection() -> CheckEntry {
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::canonicalize(p).ok())
        .and_then(|p| p.to_str().map(str::to_owned))
        .unwrap_or_default();
    windowserver_connection_entry(
        is_unbundled(cua_driver_core::embedded_mode(), &exe),
        crate::input::skylight::windowserver_connection_invalid(),
    )
}

fn windowserver_connection_entry(unbundled: bool, invalid_seen: bool) -> CheckEntry {
    let hint = WINDOWSERVER_INVALID_HINT;
    if invalid_seen {
        return CheckEntry::fail(
            NAME_WINDOWSERVER_CONNECTION,
            "SLPSPostEventRecordTo returned 1002 (invalid connection): background focus steps are failing.",
            hint,
        );
    }
    if unbundled {
        return CheckEntry::fail(
            NAME_WINDOWSERVER_CONNECTION,
            "Running unbundled (outside CuaDriver.app): the daemon is its own responsible process and its no-raise focus steps are expected to fail with 1002.",
            hint,
        );
    }
    CheckEntry::pass(
        NAME_WINDOWSERVER_CONNECTION,
        "No invalid WindowServer connection observed.",
    )
}

pub(crate) fn check_platform_supported() -> CheckEntry {
    // Reaching this code path on macOS implies a supported platform —
    // the macOS build is gated behind `cfg(target_os = "macos")`.
    let os_version = sw_vers_product_version().unwrap_or_else(|| "unknown".to_owned());
    let arch = arch_label();
    CheckEntry::pass(
        NAME_PLATFORM_SUPPORTED,
        format!("macOS {os_version} ({arch})"),
    )
    .with_data(CheckData {
        os_version: Some(os_version),
        architecture: Some(arch.to_owned()),
        ..Default::default()
    })
}

pub(crate) fn check_bundle_identity() -> CheckEntry {
    let bid = current_bundle_identifier();
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::canonicalize(p).ok())
        .and_then(|p| p.to_str().map(str::to_owned))
        .unwrap_or_default();

    if cua_driver_core::embedded_mode() {
        let parent_process_id = unsafe { libc::getppid() } as u32;
        let observed_host_bundle_id = application_bundle_identifier_for_pid(parent_process_id);
        let configured_host_bundle_id = std::env::var(cua_driver_core::HOST_BUNDLE_ID_ENV)
            .ok()
            .filter(|id| !id.trim().is_empty());
        return check_embedded_bundle_identity(
            observed_host_bundle_id,
            configured_host_bundle_id,
            parent_process_id,
            exe,
        );
    }

    standalone_bundle_identity(bid, exe)
}

fn standalone_bundle_identity(bid: Option<String>, exe: String) -> CheckEntry {
    let data = CheckData {
        bundle_identifier: bid.clone(),
        executable_path: if exe.is_empty() { None } else { Some(exe) },
        identity_source: Some("current_process".to_owned()),
        ..Default::default()
    };
    if bid.as_deref() == Some(CANONICAL_BUNDLE_ID) {
        return CheckEntry::pass(
            NAME_BUNDLE_IDENTITY,
            format!("Bundle is {CANONICAL_BUNDLE_ID}."),
        )
        .with_data(data);
    }
    let message = match bid.as_deref() {
        None | Some("") => "Process has no CFBundleIdentifier.".to_owned(),
        Some(other) => format!("Bundle is {other}, not {CANONICAL_BUNDLE_ID}."),
    };
    let hint = "This bundle check does not identify the app or executable macOS attributes \
                this process's permission request to. For standalone CuaDriver, start the \
                daemon inside CuaDriver.app with `cua-driver permissions grant` and \
                connect via `cua-driver mcp`. For an embedded or linked driver, use the \
                host's launch and permission setup instead.";

    CheckEntry::fail(NAME_BUNDLE_IDENTITY, message, hint).with_data(data)
}
fn check_embedded_bundle_identity(
    observed_host_bundle_id: Option<String>,
    configured_host_bundle_id: Option<String>,
    parent_process_id: u32,
    executable_path: String,
) -> CheckEntry {
    let data = CheckData {
        bundle_identifier: observed_host_bundle_id.clone(),
        configured_bundle_identifier: configured_host_bundle_id.clone(),
        executable_path: if executable_path.is_empty() {
            None
        } else {
            Some(executable_path)
        },
        identity_source: Some("parent_application".to_owned()),
        parent_process_id: Some(parent_process_id),
        ..Default::default()
    };

    let Some(observed) = observed_host_bundle_id else {
        return CheckEntry::fail(
            NAME_BUNDLE_IDENTITY,
            "Embedded mode is set, but the parent process is not an identifiable macOS application.",
            "Spawn `cua-driver serve --embedded` directly from the signed host app process. Do not launch it through a shell, gateway, `open`, or NSWorkspace.",
        )
        .with_data(data);
    };

    if let Some(configured) = configured_host_bundle_id {
        if configured != observed {
            return CheckEntry::fail(
                NAME_BUNDLE_IDENTITY,
                format!(
                    "Observed host bundle is {observed}, but the configured host bundle is {configured}."
                ),
                "Spawn the embedded daemon directly from the configured host application, or correct CUA_DRIVER_HOST_BUNDLE_ID.",
            )
            .with_data(data);
        }
    }

    CheckEntry::pass(
        NAME_BUNDLE_IDENTITY,
        format!("Embedded daemon is directly hosted by {observed}."),
    )
    .with_data(data)
}

fn check_tcc_accessibility() -> CheckEntry {
    // Reuse the shared probe — do not duplicate AXIsProcessTrusted.
    accessibility_check_for_scope(accessibility_scope(), current_bundle_identifier())
}

#[cfg(test)]
fn accessibility_check(granted: bool, bundle_identifier: Option<String>) -> CheckEntry {
    let scope = if granted {
        AccessibilityScope::AllApps
    } else {
        AccessibilityScope::None
    };
    accessibility_check_for_scope(scope, bundle_identifier)
}

fn accessibility_check_for_scope(
    scope: AccessibilityScope,
    bundle_identifier: Option<String>,
) -> CheckEntry {
    let data = CheckData {
        bundle_identifier,
        accessibility_scope: Some(scope.as_str().to_owned()),
        ..Default::default()
    };
    match scope {
        AccessibilityScope::AllApps => {
            CheckEntry::pass(NAME_TCC_ACCESSIBILITY, "Accessibility is granted.").with_data(data)
        }
        AccessibilityScope::PerApp => CheckEntry::pass(
            NAME_TCC_ACCESSIBILITY,
            "Accessibility is granted for selected applications only (per-app). \
             Unselected apps will refuse requests, and selected apps set to Ask First \
             still require your approval under System & App Protection Override.",
        )
        .with_data(data),
        AccessibilityScope::None => CheckEntry::fail(
            NAME_TCC_ACCESSIBILITY,
            "Accessibility is NOT granted for this process.",
            "Grant Accessibility to the app or executable macOS attributes this process's \
             permission request to in System Settings → Privacy & Security → Accessibility. \
             For standalone CuaDriver, use CuaDriver.app. For an embedded or linked driver, \
             follow the host's permission setup; a grant to a separate CuaDriver.app does not \
             verify this process's access.",
        )
        .with_data(data),
    }
}

fn check_tcc_screen_recording() -> CheckEntry {
    screen_recording_check(screen_recording_granted(), current_bundle_identifier())
}

fn screen_recording_check(granted: bool, bundle_identifier: Option<String>) -> CheckEntry {
    let data = CheckData {
        bundle_identifier,
        ..Default::default()
    };
    if granted {
        return CheckEntry::pass(NAME_TCC_SCREEN_RECORDING, "Screen Recording is granted.")
            .with_data(data);
    }
    CheckEntry::fail(
        NAME_TCC_SCREEN_RECORDING,
        "Screen Recording is NOT granted for this process.",
        "Grant Screen Recording to the app or executable macOS attributes this process's \
         permission request to in System Settings → Privacy & Security → Screen Recording. \
         For standalone CuaDriver, use CuaDriver.app. For an embedded or linked driver, \
         follow the host's permission setup; a grant to a separate CuaDriver.app does not \
         verify this process's access.",
    )
    .with_data(data)
}

fn input_monitoring_check(granted: bool) -> CheckEntry {
    // A missing optional grant must not degrade an otherwise healthy driver.
    CheckEntry::pass(
        NAME_TCC_INPUT_MONITORING,
        if granted {
            "Input Monitoring is granted."
        } else {
            "Input Monitoring is not granted. It is optional and not used for sending input."
        },
    )
    .with_data(CheckData {
        input_monitoring: Some(granted),
        ..Default::default()
    })
}

fn secure_event_input_check(enabled: Option<bool>) -> CheckEntry {
    // Any focused password field turns this on, so it never fails the report.
    match enabled {
        Some(false) => CheckEntry::pass(NAME_SECURE_EVENT_INPUT, "Secure Event Input is inactive."),
        Some(true) => CheckEntry::pass(
            NAME_SECURE_EVENT_INPUT,
            "Secure Event Input is active. macOS hides key presses from event listeners; \
             the driver still sends keys.",
        ),
        None => CheckEntry::skip(
            NAME_SECURE_EVENT_INPUT,
            "Could not read the Secure Event Input state: the main thread did not respond.",
        ),
    }
    .with_data(CheckData {
        secure_event_input_enabled: enabled,
        ..Default::default()
    })
}

fn check_ax_capability() -> CheckEntry {
    // The AX trust gate is the same probe `tcc_accessibility` runs, but
    // ax_capability is the consumer-facing "can I actually drive UI" signal.
    // We separate them so a future change (e.g. capability degraded without
    // TCC denial) doesn't break either contract.
    ax_capability_check(accessibility_scope())
}

fn ax_capability_check(scope: AccessibilityScope) -> CheckEntry {
    let data = CheckData {
        accessibility_scope: Some(scope.as_str().to_owned()),
        ..Default::default()
    };
    match scope {
        AccessibilityScope::AllApps => {
            CheckEntry::pass(NAME_AX_CAPABILITY, "AX is trusted and reachable.").with_data(data)
        }
        AccessibilityScope::PerApp => CheckEntry::pass(
            NAME_AX_CAPABILITY,
            "AX is trusted for selected applications only (per-app); unselected apps \
             will refuse requests with kAXErrorAPIDisabled, and selected apps set to \
             Ask First still require approval.",
        )
        .with_data(data),
        AccessibilityScope::None => CheckEntry::fail(
            NAME_AX_CAPABILITY,
            "AX is not trusted; UI inspection and event posting will fail.",
            "Resolve tcc_accessibility first — AX capability follows directly from the \
             Accessibility TCC grant.",
        )
        .with_data(data),
    }
}

fn check_screen_capture_capability() -> CheckEntry {
    // SCShareableContent::get() is not a read-only probe on recent macOS:
    // it may trigger the separate private-window-picker bypass consent when
    // consent has not been recorded. `health_report` stays read-only by
    // reporting only the cached result of any real warm-up capture already
    // completed in this process, never starting a new probe here.
    screen_capture_capability_entry(crate::capture::capture_readiness())
}

fn screen_capture_capability_entry(readiness: CaptureReadiness) -> CheckEntry {
    let data = CheckData {
        capture_ready: Some(readiness.ready),
        capture_ready_reason: readiness.reason,
        capture_warmup_ms: readiness.warmup_ms,
        ..Default::default()
    };
    if readiness.ready {
        let message = match readiness.warmup_ms {
            Some(ms) => format!("ScreenCaptureKit warm-up probe succeeded in {ms} ms."),
            None => "ScreenCaptureKit warm-up probe succeeded.".to_owned(),
        };
        return CheckEntry::pass(NAME_SCREEN_CAPTURE_CAPABILITY, message).with_data(data);
    }
    CheckEntry::skip(
        NAME_SCREEN_CAPTURE_CAPABILITY,
        "Direct ScreenCaptureKit readiness was not probed because health_report is read-only. For standalone CuaDriver, use `cua-driver permissions grant` to request and verify it explicitly. For an embedded or linked driver, use the host's permission flow for the app or executable macOS attributes this process's permission request to; the standalone command does not verify the host's capture readiness.",
    )
    .with_data(data)
}

// ── Helpers ──────────────────────────────────────────────────────────────────

pub(super) fn application_bundle_identifier_for_pid(pid: u32) -> Option<String> {
    use core_foundation::url::kCFURLPOSIXPathStyle;
    use security_framework::os::macos::code_signing::{Flags, GuestAttributes, SecCode};

    let mut attributes = GuestAttributes::new();
    attributes.set_pid(pid as libc::pid_t);
    let code = SecCode::copy_guest_with_attribues(None, &attributes, Flags::NONE).ok()?;
    let url = code.path(Flags::NONE).ok()?;
    let path = std::path::PathBuf::from(url.get_file_system_path(kCFURLPOSIXPathStyle).to_string());
    let bundle_path = path
        .ancestors()
        .find(|candidate| candidate.extension().is_some_and(|ext| ext == "app"))?;
    let bundle_url = core_foundation::url::CFURL::from_path(bundle_path, true)?;
    let bundle = core_foundation::bundle::CFBundle::new(bundle_url)?;
    bundle_identifier(&bundle)
}

fn bundle_identifier(bundle: &core_foundation::bundle::CFBundle) -> Option<String> {
    use core_foundation::base::TCFType;
    use core_foundation::string::CFString;

    unsafe {
        let id_ref = core_foundation::bundle::CFBundleGetIdentifier(bundle.as_concrete_TypeRef());
        if id_ref.is_null() {
            return None;
        }
        let id = CFString::wrap_under_get_rule(id_ref).to_string();
        (!id.is_empty()).then_some(id)
    }
}

/// Read the running process's `CFBundleIdentifier` via CoreFoundation.
/// Returns `None` when the process has no associated bundle (e.g.
/// running the bare binary outside `CuaDriver.app`).
pub(crate) fn current_bundle_identifier() -> Option<String> {
    use core_foundation::base::TCFType;
    use core_foundation::bundle::{CFBundle, CFBundleGetMainBundle};

    unsafe {
        let raw = CFBundleGetMainBundle();
        if raw.is_null() {
            return None;
        }
        // CFBundleGetMainBundle returns a borrowed reference; wrap it
        // without retaining and read the bundle identifier. `bundle`
        // intentionally doesn't drop the underlying CF object.
        let bundle = CFBundle::wrap_under_get_rule(raw);
        bundle_identifier(&bundle)
    }
}

/// The macOS product version — e.g. "14.5". Used in the
/// `platform_supported` message; failure falls back to "unknown".
///
/// Read in-process from the `kern.osproductversion` sysctl. The previous
/// implementation spawned `/usr/bin/sw_vers` — a full fork/exec (several
/// ms) on every health_report call — to read the same value.
pub(crate) fn sw_vers_product_version() -> Option<String> {
    let name = std::ffi::CString::new("kern.osproductversion").ok()?;
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: name is a valid NUL-terminated C string, buf/len describe a
    // real writable buffer, and sysctlbyname writes at most `len` bytes.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len == 0 {
        return None;
    }
    // `len` includes the trailing NUL when present.
    let bytes = &buf[..len];
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let v = std::str::from_utf8(&bytes[..end]).ok()?.trim().to_owned();
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

/// `arm64` / `x86_64`. Matches the label scheme used by `telemetry::arch`.
fn arch_label() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        other => other,
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_diagnostics_report_state_without_degrading_the_driver() {
        for granted in [false, true] {
            let check = input_monitoring_check(granted);
            assert_eq!(check.status, CheckStatus::Pass);
            assert_eq!(
                serde_json::json!(check)["data"]["input_monitoring"],
                granted
            );
        }
        for enabled in [false, true] {
            let check = secure_event_input_check(Some(enabled));
            assert_eq!(check.status, CheckStatus::Pass);
            assert_eq!(
                serde_json::json!(check)["data"]["secure_event_input_enabled"],
                enabled
            );
        }
        let unknown = secure_event_input_check(None);
        assert_eq!(unknown.status, CheckStatus::Skip);
        assert!(serde_json::json!(unknown).get("data").is_none());
    }

    #[test]
    fn unbundled_detection_follows_embedding_and_bundle_path() {
        assert!(is_unbundled(false, "/usr/local/bin/cua-driver"));
        assert!(!is_unbundled(true, "/usr/local/bin/cua-driver"));
        assert!(!is_unbundled(
            false,
            "/Applications/CuaDriver.app/Contents/MacOS/cua-driver"
        ));
        // A host app that links the driver in-process (the macOS image's daemon).
        assert!(!is_unbundled(
            false,
            "/Applications/Cua Spacesd.app/Contents/MacOS/cua-spacesd"
        ));
        // Not a bundle: a path that merely mentions an app, or a bare binary.
        assert!(is_unbundled(false, "/tmp/Foo.app/cua-driver"));
        assert!(is_unbundled(false, "/usr/local/bin/cua-spacesd"));
    }

    #[test]
    fn windowserver_check_fails_loudly_when_invalid_or_unbundled() {
        let seen = windowserver_connection_entry(false, true);
        assert_eq!(seen.status, CheckStatus::Fail);
        assert!(seen.message.contains("1002"));
        assert!(seen.hint.unwrap().contains("cua-driver permissions grant"));
        assert_eq!(
            windowserver_connection_entry(true, false).status,
            CheckStatus::Fail
        );
        assert_eq!(
            windowserver_connection_entry(false, false).status,
            CheckStatus::Pass
        );
    }
    use cua_driver_core::health_report::{CheckStatus, HealthReportTool};
    use cua_driver_core::tool::Tool;
    use std::sync::Arc;

    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        crate::permissions::test_env_lock()
    }

    fn swap_env(var: &str, value: Option<&str>) -> Option<std::ffi::OsString> {
        let original = std::env::var_os(var);
        match value {
            Some(v) => std::env::set_var(var, v),
            None => std::env::remove_var(var),
        }
        original
    }

    fn restore_env(var: &str, original: Option<std::ffi::OsString>) {
        match original {
            Some(value) => std::env::set_var(var, value),
            None => std::env::remove_var(var),
        }
    }

    #[test]
    fn permission_remediation_preserves_attribution_uncertainty() {
        let mut wrong_hints = Vec::new();
        for check in [accessibility_check, screen_recording_check] {
            for bid in [
                None,
                Some(CANONICAL_BUNDLE_ID.to_owned()),
                Some("com.example.host".to_owned()),
            ] {
                let denied = check(false, bid.clone());
                assert_eq!(denied.status, CheckStatus::Fail);
                assert_eq!(
                    denied
                        .data
                        .as_ref()
                        .and_then(|d| d.bundle_identifier.clone()),
                    bid
                );
                let hint = denied.hint.unwrap();
                if !hint.contains("app or executable macOS attributes")
                    || !hint.contains("For standalone CuaDriver")
                {
                    wrong_hints.push(format!("{} {bid:?}: {hint}", denied.name));
                }
                let granted = check(true, bid.clone());
                assert_eq!(granted.status, CheckStatus::Pass);
                assert!(granted.hint.is_none());
                assert_eq!(granted.data.and_then(|d| d.bundle_identifier), bid);
            }
        }
        assert!(wrong_hints.is_empty(), "{}", wrong_hints.join("\n"));
    }

    #[test]
    fn bundle_remediation_qualifies_standalone_launch_in_both_failure_branches() {
        let mut wrong_hints = Vec::new();
        for bid in [
            None,
            Some(String::new()),
            Some("com.example.host".to_owned()),
        ] {
            let entry = standalone_bundle_identity(bid.clone(), "/tmp/host".to_owned());
            assert_eq!(entry.status, CheckStatus::Fail);
            let hint = entry.hint.unwrap();
            if !hint.contains("For standalone CuaDriver")
                || !hint.contains("does not identify")
                || hint.contains("TCC grants will be attributed to")
            {
                wrong_hints.push(format!("{bid:?}: {hint}"));
            }
            let data = entry.data.unwrap();
            assert_eq!(data.bundle_identifier, bid);
            assert_eq!(data.executable_path.as_deref(), Some("/tmp/host"));
            assert_eq!(data.identity_source.as_deref(), Some("current_process"));
        }
        let entry = standalone_bundle_identity(Some(CANONICAL_BUNDLE_ID.to_owned()), String::new());
        assert_eq!(entry.status, CheckStatus::Pass);
        assert!(entry.hint.is_none());
        assert!(wrong_hints.is_empty(), "{}", wrong_hints.join("\n"));
    }

    #[tokio::test]
    async fn capture_remediation_through_actual_provider_dispatcher_is_owner_scoped() {
        let tool = HealthReportTool::new(Arc::new(MacosHealthProvider));
        let result = tool
            .invoke(serde_json::json!({"include": [NAME_SCREEN_CAPTURE_CAPABILITY]}))
            .await;
        let report = result.structured_content.unwrap();
        let check = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == NAME_SCREEN_CAPTURE_CAPABILITY)
            .unwrap();
        assert_eq!(check["status"], "skip");
        let message = check["message"].as_str().unwrap();
        assert!(message.contains("For standalone CuaDriver"), "{message}");
        assert!(message.contains("does not verify"), "{message}");
    }

    #[test]
    fn screen_capture_capability_is_not_probed_by_read_only_health_report() {
        let entry = check_screen_capture_capability();
        assert_eq!(entry.status, CheckStatus::Skip);
        assert!(entry.message.contains("permissions grant"));
        let data = entry.data.expect("readiness data attached");
        assert_eq!(data.capture_ready, Some(false));
    }

    #[test]
    fn screen_capture_capability_reports_completed_warmup_readiness() {
        let pending = screen_capture_capability_entry(CaptureReadiness {
            ready: false,
            reason: Some("warming".into()),
            warmup_ms: None,
        });
        assert_eq!(pending.status, CheckStatus::Skip);
        let pending_data = pending.data.expect("pending readiness data");
        assert_eq!(pending_data.capture_ready, Some(false));
        assert_eq!(
            pending_data.capture_ready_reason.as_deref(),
            Some("warming")
        );
        assert_eq!(pending_data.capture_warmup_ms, None);

        let ready = screen_capture_capability_entry(CaptureReadiness {
            ready: true,
            reason: None,
            warmup_ms: Some(142),
        });
        assert_eq!(ready.status, CheckStatus::Pass);
        assert!(ready.message.contains("142 ms"), "{}", ready.message);
        let ready_data = ready.data.expect("ready data");
        assert_eq!(ready_data.capture_ready, Some(true));
        assert_eq!(ready_data.capture_ready_reason, None);
        assert_eq!(ready_data.capture_warmup_ms, Some(142));
    }

    #[test]
    fn bundle_identity_in_test_host_fails_with_full_shape() {
        let _guard = env_lock();
        let embedded = swap_env(cua_driver_core::EMBEDDED_ENV, None);

        // The Rust test binary runs outside CuaDriver.app, so its
        // bundle id is either absent or not com.trycua.driver. Either
        // way the documented fail-mode shape applies: message + hint
        // + data + (when bid is present) bundle_identifier surfaced.
        //
        // This is the same fixture pattern the Swift PR used: the
        // test environment naturally reproduces the canonical
        // attribution-drift fail mode without any mocking.
        let entry = check_bundle_identity();
        assert_eq!(
            entry.status,
            CheckStatus::Fail,
            "expected bundle_identity to fail in the test host environment"
        );
        assert!(!entry.message.is_empty());
        assert!(
            entry.hint.is_some(),
            "fail entries must carry a remediation hint"
        );
        let data = entry.data.expect("fail entries must carry diagnostic data");
        // executable_path is always available when current_exe()
        // works; surface it so consumers can locate the wrong binary.
        assert!(
            data.executable_path.is_some(),
            "executable_path must be set so consumers can identify the wrong binary"
        );

        restore_env(cua_driver_core::EMBEDDED_ENV, embedded);
    }

    #[test]
    fn embedded_bundle_identity_passes_for_observed_host() {
        let entry = check_embedded_bundle_identity(
            Some("com.example.host".to_owned()),
            Some("com.example.host".to_owned()),
            1234,
            "/usr/local/bin/cua-driver".to_owned(),
        );
        assert_eq!(entry.status, CheckStatus::Pass);
        assert!(entry.message.contains("com.example.host"));
        assert!(entry.hint.is_none());
        let data = entry.data.expect("diagnostic data expected");
        assert_eq!(data.bundle_identifier.as_deref(), Some("com.example.host"));
        assert_eq!(
            data.configured_bundle_identifier.as_deref(),
            Some("com.example.host")
        );
        assert_eq!(data.identity_source.as_deref(), Some("parent_application"));
        assert_eq!(data.parent_process_id, Some(1234));
    }

    #[test]
    fn embedded_bundle_identity_fails_without_observable_host() {
        let entry = check_embedded_bundle_identity(
            None,
            Some("com.example.host".to_owned()),
            1234,
            "/usr/local/bin/cua-driver".to_owned(),
        );
        assert_eq!(entry.status, CheckStatus::Fail);
        assert!(entry
            .message
            .contains("not an identifiable macOS application"));
        assert!(entry.hint.is_some());
    }

    #[test]
    fn embedded_bundle_identity_fails_on_configured_host_mismatch() {
        let entry = check_embedded_bundle_identity(
            Some("com.example.gateway".to_owned()),
            Some("com.example.host".to_owned()),
            1234,
            "/usr/local/bin/cua-driver".to_owned(),
        );
        assert_eq!(entry.status, CheckStatus::Fail);
        assert!(entry.message.contains("com.example.gateway"));
        assert!(entry.message.contains("com.example.host"));
        assert!(entry.hint.is_some());
    }

    // End-to-end through the dispatcher — checks every macOS canonical
    // name appears in the response and the response shape matches the
    // documented contract.
    #[tokio::test]
    async fn invoke_full_run_produces_macos_check_set() {
        let provider = Arc::new(MacosHealthProvider);
        let tool = HealthReportTool::new(provider);
        let result = tool.invoke(serde_json::json!({})).await;
        assert!(
            result.is_error.is_none(),
            "health_report must never set isError"
        );
        let structured = result.structured_content.expect("structured payload");
        assert_eq!(structured["platform"], "darwin");
        assert_eq!(structured["schema_version"], "1");
        let names: Vec<&str> = structured["checks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        // Every documented macOS check appears, in declared order.
        let expected: Vec<&str> = MACOS_CHECK_NAMES.to_vec();
        assert_eq!(names, expected);
    }

    /// The in-process sysctl read must report exactly what `sw_vers`
    /// reports — it replaced a per-call fork/exec of that binary.
    #[test]
    fn product_version_matches_sw_vers() {
        let ours = sw_vers_product_version().expect("kern.osproductversion should be readable");
        assert!(
            ours.chars().all(|c| c.is_ascii_digit() || c == '.'),
            "{ours:?}"
        );
        let output = std::process::Command::new("/usr/bin/sw_vers")
            .arg("-productVersion")
            .output()
            .expect("sw_vers should run on a macOS test host");
        let reference = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        assert_eq!(ours, reference);
    }

    #[test]
    fn accessibility_checks_surface_per_app_scope_without_failing_report() {
        let per_app_tcc = accessibility_check_for_scope(
            AccessibilityScope::PerApp,
            Some(CANONICAL_BUNDLE_ID.to_owned()),
        );
        assert_eq!(per_app_tcc.status, CheckStatus::Pass);
        assert!(per_app_tcc.hint.is_none());
        assert!(
            per_app_tcc.message.contains("per-app"),
            "{}",
            per_app_tcc.message
        );
        assert!(
            per_app_tcc
                .message
                .contains("System & App Protection Override"),
            "{}",
            per_app_tcc.message
        );
        let tcc_data = per_app_tcc.data.expect("tcc data");
        assert_eq!(tcc_data.accessibility_scope.as_deref(), Some("per_app"));
        assert_eq!(
            tcc_data.bundle_identifier.as_deref(),
            Some(CANONICAL_BUNDLE_ID)
        );

        let all_apps_tcc = accessibility_check_for_scope(
            AccessibilityScope::AllApps,
            Some("com.example.host".into()),
        );
        assert_eq!(all_apps_tcc.status, CheckStatus::Pass);
        assert_eq!(all_apps_tcc.message, "Accessibility is granted.");
        assert_eq!(
            all_apps_tcc
                .data
                .and_then(|d| d.accessibility_scope)
                .as_deref(),
            Some("all_apps")
        );

        let per_app_ax = ax_capability_check(AccessibilityScope::PerApp);
        assert_eq!(per_app_ax.status, CheckStatus::Pass);
        assert!(
            per_app_ax.message.contains("per-app"),
            "{}",
            per_app_ax.message
        );
        assert_eq!(
            per_app_ax
                .data
                .and_then(|d| d.accessibility_scope)
                .as_deref(),
            Some("per_app")
        );

        let denied_ax = ax_capability_check(AccessibilityScope::None);
        assert_eq!(denied_ax.status, CheckStatus::Fail);
        assert!(denied_ax.hint.is_some());
        assert_eq!(
            denied_ax
                .data
                .and_then(|d| d.accessibility_scope)
                .as_deref(),
            Some("none")
        );
    }
}

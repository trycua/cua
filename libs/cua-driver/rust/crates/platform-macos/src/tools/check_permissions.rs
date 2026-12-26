// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{ProtectedResourceOwnership, Tool, ToolDef},
};
use serde_json::Value;
use std::{future::Future, path::Path, sync::Arc, time::Duration};

use super::ToolState;
use crate::permission_observation::{DirectCaptureEvidenceStore, DirectCaptureVerification};
use crate::permissions::status::{
    accessibility_scope, current_status, input_monitoring_granted, request_next_missing,
    screen_recording_granted, AccessibilityScope,
};

/// Private argv sentinel shared by the trusted CLI launcher and the public
/// launch_app refusal.
pub const PERMISSIONS_HOST_REQUEST_ARG: &str = "__permissions-host-request";

pub struct CheckPermissionsTool {
    def: ToolDef,
    state: Arc<ToolState>,
}

impl CheckPermissionsTool {
    pub fn new(state: Arc<ToolState>) -> Self {
        Self { def: def(), state }
    }
}

/// LaunchServices-hosted permission entrypoint. This is deliberately
/// not registered as an agent tool or exposed on the daemon socket: the
/// standalone `permissions grant` / `permissions status` commands launch the
/// app bundle so the answer (and any macOS prompt) belongs to the app, and
/// macOS owns the actual approval UI. `prompt: false` only reads.
pub async fn request_from_launchservices_host(
    prompt: bool,
    probe_direct_capture: bool,
) -> ToolResult {
    let tool = CheckPermissionsTool::new(Arc::new(ToolState::new(false, false, None)));
    tool.invoke(serde_json::json!({
        "prompt": prompt,
        "probe_direct_capture": probe_direct_capture,
    }))
    .await
}

fn driver_bundle_id_for_executable(executable: &str) -> Option<&'static str> {
    if executable.contains("/CuaDriverLocal.app/Contents/MacOS/") {
        Some("com.trycua.driver.local")
    } else if executable.contains("/CuaDriver.app/Contents/MacOS/") {
        Some("com.trycua.driver")
    } else {
        None
    }
}

fn current_executable() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|path| std::fs::canonicalize(path).ok())
        .and_then(|path| path.to_str().map(str::to_owned))
        .unwrap_or_default()
}

fn direct_capture_evidence_store_for_identity(
    executable: &str,
    home: &Path,
    attribution: Option<&str>,
) -> Option<DirectCaptureEvidenceStore> {
    if attribution != Some("driver-daemon") {
        return None;
    }
    let bundle_id = driver_bundle_id_for_executable(executable)?;
    let state_directory = match bundle_id {
        "com.trycua.driver.local" => ".cua-driver-local",
        "com.trycua.driver" => ".cua-driver",
        _ => return None,
    };
    Some(DirectCaptureEvidenceStore::new(
        home.join(state_directory)
            .join("direct-capture-verification.json"),
        bundle_id,
    ))
}

fn current_direct_capture_evidence_store(source: &Value) -> Option<DirectCaptureEvidenceStore> {
    let home = std::env::var_os("HOME")?;
    let attribution = source.get("attribution").and_then(Value::as_str);
    direct_capture_evidence_store_for_identity(&current_executable(), Path::new(&home), attribution)
}

unsafe extern "C" {
    fn responsibility_get_pid_responsible_for_pid(pid: libc::pid_t) -> libc::pid_t;
}

/// Whether macOS attributes this process's TCC checks to itself. A driver
/// reparented to launchd after its launcher exits still answers to that
/// launcher's host, so the parent pid alone does not prove it.
fn is_own_responsible_process() -> bool {
    let pid = unsafe { libc::getpid() };
    unsafe { responsibility_get_pid_responsible_for_pid(pid) == pid }
}

/// Whether a successful probe from this process raised the direct-capture
/// consent alert for its own bundle rather than for the app it answers to.
fn probe_raised_own_consent_alert() -> bool {
    crate::capture_consent::macos_has_direct_capture_consent() && is_own_responsible_process()
}

/// The grant evidence that stands for consent to capture as this process: the
/// driver daemon's own record, and only while macOS confirms the daemon is
/// responsible for itself. Anything else would raise its alert for another app.
pub(crate) fn consent_evidence_store_for_identity(
    executable: &str,
    home: &Path,
    attribution: Option<&str>,
    own_responsible: bool,
) -> Option<DirectCaptureEvidenceStore> {
    if !own_responsible {
        return None;
    }
    direct_capture_evidence_store_for_identity(executable, home, attribution)
}

/// [`consent_evidence_store_for_identity`] for the running process.
pub(crate) fn driver_daemon_direct_capture_evidence_store() -> Option<DirectCaptureEvidenceStore> {
    let home = std::env::var_os("HOME")?;
    let source = permission_source(false, None);
    consent_evidence_store_for_identity(
        &current_executable(),
        Path::new(&home),
        source.get("attribution").and_then(Value::as_str),
        is_own_responsible_process(),
    )
}

/// (A) Real ScreenCaptureKit capability probe — what THIS process can
/// actually capture right now, independent of the CGPreflight cache.
///
/// `CGPreflightScreenCaptureAccess()` (used by `screen_recording_granted`)
/// answers from a per-process cache that goes stale after `tccutil reset`
/// and is unreliable for CLI / child processes — the same finding Peekaboo
/// documents. `SCShareableContent::get()` does a live query: it only
/// returns displays when the answering process can genuinely capture. When
/// it disagrees with the preflight boolean, the preflight one is lying.
///
/// Listing content alone does not make macOS ask for its direct-capture
/// consent (measured on macOS 26.5), so the probe also takes one tiny frame:
/// the consent then appears during this explicit grant, not over the user's
/// window during later background work (CUA-1792). The probe wakes a display
/// that is off before it lists content, since an off display is not listed.
fn screen_recording_capturable() -> bool {
    crate::capture::capture_probe_frame()
}

const DIRECT_CAPTURE_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirectCaptureProbeResult {
    Ready,
    Unavailable,
    TimedOut,
    Failed,
}

impl DirectCaptureProbeResult {
    fn response_fields(self) -> (Option<bool>, &'static str, Option<Value>) {
        match self {
            Self::Ready => (Some(true), "ready", None),
            Self::Unavailable => (Some(false), "unavailable", None),
            Self::TimedOut => (
                None,
                "timed_out",
                Some(serde_json::json!({
                    "code": "direct_capture_probe_timed_out",
                    "message": "The ScreenCaptureKit capability probe did not complete within 10 seconds.",
                })),
            ),
            Self::Failed => (
                None,
                "probe_failed",
                Some(serde_json::json!({
                    "code": "direct_capture_probe_failed",
                    "message": "The ScreenCaptureKit capability probe could not complete.",
                })),
            ),
        }
    }
}

async fn run_direct_capture_probe<F>(timeout: Duration, probe: F) -> DirectCaptureProbeResult
where
    F: Future<Output = Result<bool, tokio::task::JoinError>>,
{
    match tokio::time::timeout(timeout, probe).await {
        Ok(Ok(true)) => DirectCaptureProbeResult::Ready,
        Ok(Ok(false)) => DirectCaptureProbeResult::Unavailable,
        Ok(Err(error)) => {
            tracing::warn!(%error, "direct ScreenCaptureKit capability probe failed");
            DirectCaptureProbeResult::Failed
        }
        Err(_) => DirectCaptureProbeResult::TimedOut,
    }
}

async fn bounded_screen_recording_capturable() -> DirectCaptureProbeResult {
    run_direct_capture_probe(
        DIRECT_CAPTURE_PROBE_TIMEOUT,
        tokio::task::spawn_blocking(screen_recording_capturable),
    )
    .await
}

fn should_probe_direct_capture(
    should_prompt: bool,
    screen_recording: bool,
    probe_direct_capture: bool,
) -> bool {
    should_prompt && screen_recording && probe_direct_capture
}

fn should_prompt_permissions(requested: bool, host_owns_permission_ux: bool) -> bool {
    requested && !cua_driver_core::embedded_mode() && !host_owns_permission_ux
}

fn resolve_direct_capture_verification(
    store: Option<&DirectCaptureEvidenceStore>,
    probe: Option<DirectCaptureProbeResult>,
    consent_alert_raised: bool,
) -> Result<Option<DirectCaptureVerification>, Value> {
    match probe {
        None => Ok(store.and_then(DirectCaptureEvidenceStore::load)),
        Some(DirectCaptureProbeResult::Ready) => {
            let Some(store) = store else {
                return Err(serde_json::json!({
                    "code": "direct_capture_verification_store_unavailable",
                    "message": "the installed product identity or user home directory is unavailable",
                }));
            };
            store
                .record_now(consent_alert_raised)
                .map(Some)
                .map_err(|error| {
                    let message = match store.clear() {
                        Ok(()) => error,
                        Err(clear_error) => {
                            format!(
                                "{error}; clear prior direct-capture verification: {clear_error}"
                            )
                        }
                    };
                    serde_json::json!({
                        "code": "direct_capture_verification_store_failed",
                        "message": message,
                    })
                })
        }
        Some(_) => {
            let Some(store) = store else {
                return Ok(None);
            };
            store.clear().map(|()| None).map_err(|error| {
                serde_json::json!({
                    "code": "direct_capture_verification_store_failed",
                    "message": error,
                })
            })
        }
    }
}

/// The process macOS charges this process's TCC requests to, or `None` when
/// the kernel does not say.
fn responsible_pid() -> Option<libc::pid_t> {
    let pid = unsafe { responsibility_get_pid_responsible_for_pid(libc::getpid()) };
    (pid > 0).then_some(pid)
}

pub(crate) fn embedded_host_is_responsible() -> bool {
    cua_driver_core::embedded_mode()
        && responsible_pid().is_some_and(|pid| pid > 1 && pid == unsafe { libc::getppid() })
}

/// Whose TCC grants this process uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TccIdentity {
    /// Its own responsible process, running from a CuaDriver app bundle.
    DriverDaemon(&'static str),
    /// Its own responsible process, running outside any CuaDriver bundle.
    OwnExecutable,
    /// macOS charges another process: the app that started this one.
    ResponsibleApp(libc::pid_t),
    /// macOS did not report the responsible process.
    Unknown,
}

/// The parent pid says nothing here: a daemon whose launching shell exited is
/// reparented to launchd (ppid 1) yet stays charged to the app that started it.
fn tcc_identity(
    driver_bundle_id: Option<&'static str>,
    pid: libc::pid_t,
    responsible_pid: Option<libc::pid_t>,
) -> TccIdentity {
    match (responsible_pid, driver_bundle_id) {
        (None, _) => TccIdentity::Unknown,
        (Some(responsible), _) if responsible != pid => TccIdentity::ResponsibleApp(responsible),
        (Some(_), Some(bundle_id)) => TccIdentity::DriverDaemon(bundle_id),
        (Some(_), None) => TccIdentity::OwnExecutable,
    }
}

fn caller_note(identity: TccIdentity, responsible_label: &str, exe: &str) -> String {
    match identity {
        TccIdentity::ResponsibleApp(_) => format!(
            "These booleans reflect the TCC grants of {responsible_label}, the app macOS holds \
             responsible for this process because it started it, NOT an installed CuaDriver \
             app bundle. Tool calls on this daemon use these grants. To use CuaDriver's own \
             grants instead, run `cua-driver stop`, then `cua-driver permissions grant`."
        ),
        TccIdentity::OwnExecutable => format!(
            "These booleans reflect the TCC grants of this executable ({exe}), NOT an \
             installed CuaDriver app bundle. To grant for the driver, run \
             `cua-driver permissions grant`."
        ),
        TccIdentity::Unknown | TccIdentity::DriverDaemon(_) => {
            "macOS did not report which process is responsible for this one, so these \
             booleans may belong to the app that launched it (e.g. your terminal/IDE), NOT \
             an installed CuaDriver app bundle. To grant for the driver, run \
             `cua-driver permissions grant`."
                .to_owned()
        }
    }
}

/// (B) Which TCC identity the booleans in this response reflect.
///
/// macOS attributes Accessibility / Screen-Recording to the *responsible
/// process*, not the executable path. The kernel names it, so the answer
/// reflects:
///   - the **CuaDriver daemon** (`com.trycua.driver`) when this process is
///     its own responsible process and runs from the app bundle.
///   - the **app that started it** when another process is responsible:
///     an embedding host, or a caller whose process tree spawned the daemon.
fn permission_source(
    host_owns_permission_ux: bool,
    configured_host_bundle_id: Option<&str>,
) -> serde_json::Value {
    let pid = unsafe { libc::getpid() };
    let ppid = unsafe { libc::getppid() };
    let exe = current_executable();
    let disclaimed = std::env::var_os(cua_driver_core::RESPONSIBILITY_DISCLAIMED_ENV).is_some();
    let responsible = responsible_pid();
    let responsible_executable = responsible.and_then(crate::windows::executable_for_pid);
    let responsible_bundle_id = responsible
        .and_then(|pid| super::health_report::application_bundle_identifier_for_pid(pid as u32));
    // Embedded mode: the driver is a child in a host app's responsibility
    // chain, so the probes already answer for the host's TCC identity.
    // This branch only ever downgrades attribution (host, never
    // driver-daemon), so the caller-controlled env var can't spoof an
    // elevated identity. `host_bundle_id` is advisory, not a trust signal.
    if host_owns_permission_ux || cua_driver_core::embedded_mode() {
        let host_bundle_id = configured_host_bundle_id
            .map(str::to_owned)
            .or_else(|| std::env::var(cua_driver_core::HOST_BUNDLE_ID_ENV).ok())
            .unwrap_or_default();
        return serde_json::json!({
            "attribution": "host",
            "host_bundle_id": host_bundle_id,
            "embedded": cua_driver_core::embedded_mode(),
            "direct_runtime": host_owns_permission_ux && !cua_driver_core::embedded_mode(),
            "pid": pid,
            "parent_pid": ppid,
            "responsible_pid": responsible,
            "responsible_executable": responsible_executable,
            "responsible_bundle_id": responsible_bundle_id,
            "executable": exe,
            "disclaim_env": disclaimed,
            "note": "Embedded mode: these booleans reflect the HOST app's TCC \
                     grant (the driver is a child in the host's responsibility \
                     chain). No separate driver grant exists or is needed. If a \
                     permission is NOT granted, the host app must request it — \
                     the driver never raises its own prompt.",
        });
    }
    // Daemon attribution needs both non-spoofable signals: the kernel names
    // this process as its own responsible process, and it runs from inside
    // the code-signed `CuaDriver.app` bundle. Fail closed to "caller" when
    // either is missing.
    let driver_bundle_id = driver_bundle_id_for_executable(&exe);
    let identity = tcc_identity(driver_bundle_id, pid, responsible);

    let (attribution, note) = match identity {
        TccIdentity::DriverDaemon(bundle_id) => (
            "driver-daemon",
            format!(
                "These booleans reflect the CuaDriver daemon's own TCC identity \
                 ({bundle_id}) because this process is its own responsible process."
            ),
        ),
        other => {
            let responsible_label = responsible_bundle_id
                .clone()
                .or_else(|| responsible_executable.clone())
                .unwrap_or_else(|| "the app that started it".to_owned());
            ("caller", caller_note(other, &responsible_label, &exe))
        }
    };

    serde_json::json!({
        "attribution": attribution,
        "pid": pid,
        "parent_pid": ppid,
        "responsible_pid": responsible,
        "responsible_executable": responsible_executable,
        "responsible_bundle_id": responsible_bundle_id,
        "executable": exe,
        "disclaim_env": disclaimed,
        "bundle_id": driver_bundle_id,
        "note": note,
    })
}

const PER_APP_ACCESSIBILITY_NOTE: &str = "\nℹ️  Accessibility is scoped to selected apps only \
    (Choose Apps under System & App Protection Override). Unselected apps will refuse \
    accessibility requests, and selected apps set to Ask First still require your approval.";

fn accessibility_summary_line(scope: AccessibilityScope) -> &'static str {
    match scope {
        AccessibilityScope::AllApps => "✅ Accessibility: granted.",
        AccessibilityScope::PerApp => "✅ Accessibility: granted (per-app only).",
        AccessibilityScope::None => "❌ Accessibility: NOT granted.",
    }
}

fn def() -> ToolDef {
    ToolDef {
        name: "check_permissions".into(),
        description: "Report TCC permission status and Secure Event Input state. Read-only by default. \
            Only a trusted setup route can request Accessibility and Screen Recording.\n\n\
            Returns: `accessibility`, `accessibility_scope` (`all_apps`, `per_app`, or `none`; \
            distinguishes macOS 27.3+ per-app \"Choose Apps\" access from all-applications trust), \
            `screen_recording` and optional `input_monitoring` \
            (TCC preflights; Input Monitoring is not used for sending input and is never requested), \
            `secure_event_input_enabled` (session-wide; null if unknown; true means macOS hides \
            key presses from event listeners, and the driver still sends keys), \
            `screen_recording_capturable` (a live ScreenCaptureKit \
            probe when `prompt` is true; null on read-only calls), \
            `direct_capture_status` (`ready`, `unavailable`, `timed_out`, `probe_failed`, \
            `blocked_by_screen_recording`, or `not_checked`), `direct_capture_error` (a structured \
            timeout/probe failure when applicable), `direct_capture_verification` (validated \
            source, UTC time, and bundle identity from an explicit grant probe), and `source` \
            (which TCC identity the \
            booleans reflect: the CuaDriver daemon vs the launching terminal/IDE). \
            macOS attributes grants to the responsible process, so a standalone call \
            from a terminal reports the terminal's grants, not the driver's. The \
            prompt-capable ScreenCaptureKit probe never runs when `prompt` is false. \
            Pass `probe_direct_capture:false` with `prompt:true` to register/request only \
            the two required TCC grants before separately explaining Tahoe's direct-capture \
            consent.".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "boolean",
                    "description": "Raise the system permission prompts for missing grants. Default false; only a trusted host setup route may set true.",
                    "default": false,
                },
                "probe_direct_capture": {
                    "type": "boolean",
                    "description": "When prompting and Screen Recording is granted, also run the live ScreenCaptureKit probe that may raise Tahoe's direct-capture consent. Default true. Set false for a staged Accessibility/Screen Recording request.",
                }
            },
            "additionalProperties": false,
        }),
        // Not read_only because an explicit prompt=true would raise a modal
        // dialog if invoked by the trusted host helper. The public registry
        // refuses that shape before platform dispatch.
        read_only: false,
        destructive: false,
        idempotent: true,
        open_world: false,
    }
}

#[async_trait]
impl Tool for CheckPermissionsTool {
    fn def(&self) -> &ToolDef {
        &self.def
    }

    async fn protected_resource_ownership(
        &self,
        adapter_id: &str,
        _args: &Value,
    ) -> ProtectedResourceOwnership {
        if adapter_id == "os_permission_prompt"
            && !should_prompt_permissions(true, self.state.host_owns_permission_ux)
        {
            ProtectedResourceOwnership::DriverOwned
        } else {
            ProtectedResourceOwnership::UserOwned
        }
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        // Public calls default to read-only inspection. Only the
        // LaunchServices-hosted setup route passes prompt=true.
        // Embedded mode hard-disables prompting regardless of the arg (the
        // host owns the grant flow). This and the startup gate are the only
        // `request_*` call sites, so both being gated makes prompts
        // unreachable when embedded.
        let should_prompt = should_prompt_permissions(
            args.bool_or("prompt", false),
            self.state.host_owns_permission_ux,
        );
        let probe_direct_capture = args.bool_or("probe_direct_capture", true);
        if should_prompt {
            // One permission per call, Accessibility first. Asking for both
            // at once made macOS drop the Screen Recording prompt, leaving
            // Cua Driver out of that list. Callers ask again once
            // Accessibility is on.
            let _ = request_next_missing(current_status());
        }
        let ax_scope = accessibility_scope();
        let accessibility = ax_scope.is_granted();
        let screen_recording = screen_recording_granted();
        // (A) Authoritative live probe — see `screen_recording_capturable`.
        // The probe's capture raises Tahoe's separate private-window-picker
        // bypass consent. A status/read-only call must therefore never
        // execute it. The explicit grant path opts in with
        // `prompt:true`, explains the dialog first, and verifies the result.
        let direct_capture_probe =
            if should_probe_direct_capture(should_prompt, screen_recording, probe_direct_capture) {
                Some(bounded_screen_recording_capturable().await)
            } else {
                None
            };
        let (screen_recording_capturable, direct_capture_status, direct_capture_error) =
            if !should_prompt || (screen_recording && !probe_direct_capture) {
                (None, "not_checked", None)
            } else if !screen_recording {
                (None, "blocked_by_screen_recording", None)
            } else {
                direct_capture_probe
                    .expect("eligible direct-capture probe must run")
                    .response_fields()
            };
        // (B) Which identity the booleans above belong to.
        let source = permission_source(
            self.state.host_owns_permission_ux,
            self.state.host_bundle_id.as_deref(),
        );
        let evidence_store = current_direct_capture_evidence_store(&source);
        let (direct_capture_verification, direct_capture_verification_error) =
            match resolve_direct_capture_verification(
                evidence_store.as_ref(),
                direct_capture_probe,
                probe_raised_own_consent_alert(),
            ) {
                Ok(verification) => (verification, None),
                Err(error) => (None, Some(error)),
            };
        let is_caller = source.get("attribution").and_then(|v| v.as_str()) == Some("caller");

        let input_monitoring = input_monitoring_granted();
        let secure_event_input_enabled = crate::input::diagnostics::secure_event_input_enabled();
        let sr_prefix = if screen_recording { "✅" } else { "❌" };
        let sr_state = if screen_recording {
            "granted"
        } else {
            "NOT granted"
        };
        let mut summary = format!(
            "{}\n{sr_prefix} Screen Recording: {sr_state}.",
            accessibility_summary_line(ax_scope)
        );
        if ax_scope == AccessibilityScope::PerApp {
            summary.push_str(PER_APP_ACCESSIBILITY_NOTE);
        }
        summary.push_str(if input_monitoring {
            "\n✅ Input Monitoring: granted."
        } else {
            "\nℹ️  Input Monitoring: not granted (optional, not used for sending input)."
        });
        summary.push_str(match secure_event_input_enabled {
            Some(false) => "\nSecure Event Input: inactive.",
            Some(true) => {
                "\nℹ️  Secure Event Input: active. macOS hides key presses from event listeners; \
                 the driver still sends keys."
            }
            None => "\nℹ️  Secure Event Input: unknown.",
        });
        // Flag a preflight/probe disagreement (the false-positive tell).
        if direct_capture_verification_error.is_some() {
            summary.push_str("\n⚠️  Direct-capture verification evidence could not be updated.");
        } else if screen_recording_capturable == Some(false) {
            summary.push_str(
                "\n⚠️  Screen Recording reads granted but a live capture probe failed — \
                 the grant likely belongs to a different process, not this one.",
            );
        } else if direct_capture_status == "timed_out" {
            summary.push_str(
                "\n⚠️  The direct ScreenCaptureKit readiness probe timed out; the permission \
                 check returned without waiting indefinitely.",
            );
        } else if direct_capture_status == "probe_failed" {
            summary.push_str(
                "\n⚠️  The direct ScreenCaptureKit readiness probe failed; see \
                 direct_capture_error for the bounded failure code.",
            );
        } else if screen_recording_capturable.is_none() && (!should_prompt || !probe_direct_capture)
        {
            summary.push_str(
                "\nℹ️  Direct ScreenCaptureKit readiness was not probed because this is a \
                 staged or read-only check. Run `cua-driver permissions grant` to request \
                 and verify direct capture explicitly.",
            );
        }
        // Make the attribution explicit when answering for a host or caller
        // (not the daemon).
        if source.get("attribution").and_then(|v| v.as_str()) == Some("host") {
            summary.push_str(
                "\nℹ️  Embedded mode: status reflects the HOST app's TCC grant. \
                 If a permission is missing, the host must request it — the \
                 driver will not prompt.",
            );
        }
        if is_caller {
            summary.push_str(
                "\nℹ️  Status reflects the launching app's TCC identity, not the CuaDriver \
                 daemon (com.trycua.driver). See `source` for details.",
            );
        }

        let mut structured = serde_json::json!({
            "accessibility":               accessibility,
            "accessibility_scope":         ax_scope.as_str(),
            "screen_recording":            screen_recording,
            "input_monitoring":            input_monitoring,
            "secure_event_input_enabled":  secure_event_input_enabled,
            "screen_recording_capturable": screen_recording_capturable,
            "direct_capture_status":        direct_capture_status,
            "direct_capture_error":         direct_capture_error,
            "source":                      source,
        });
        if let Some(verification) = direct_capture_verification {
            structured["direct_capture_verification"] = serde_json::json!(verification);
        }
        if let Some(error) = direct_capture_verification_error {
            structured["direct_capture_verification_error"] = error;
        }
        ToolResult::text(summary).with_structured(structured)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        crate::permissions::test_env_lock()
    }

    /// Set/remove `var`, returning the original for restore. Callers must
    /// hold `env_lock()`.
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

    fn release_evidence_store(home: &Path) -> DirectCaptureEvidenceStore {
        direct_capture_evidence_store_for_identity(
            "/Applications/CuaDriver.app/Contents/MacOS/cua-driver",
            home,
            Some("driver-daemon"),
        )
        .expect("release store")
    }

    #[test]
    fn recognizes_release_and_local_driver_bundles() {
        assert_eq!(
            driver_bundle_id_for_executable(
                "/Applications/CuaDriver.app/Contents/MacOS/cua-driver"
            ),
            Some("com.trycua.driver")
        );
        assert_eq!(
            driver_bundle_id_for_executable(
                "/Applications/CuaDriverLocal.app/Contents/MacOS/cua-driver-local"
            ),
            Some("com.trycua.driver.local")
        );
        assert_eq!(
            driver_bundle_id_for_executable("/Users/test/.local/bin/cua-driver-local"),
            None
        );
    }

    #[test]
    fn evidence_store_is_scoped_to_the_current_driver_identity() {
        let home =
            std::env::temp_dir().join(format!("cua-direct-capture-test-{}", uuid::Uuid::new_v4()));
        let release = release_evidence_store(&home);
        let local = direct_capture_evidence_store_for_identity(
            "/Applications/CuaDriverLocal.app/Contents/MacOS/cua-driver-local",
            &home,
            Some("driver-daemon"),
        )
        .expect("local store");

        release
            .record_now(true)
            .expect("record release verification");
        assert!(release.load().is_some());
        assert!(local.load().is_none());
        assert!(direct_capture_evidence_store_for_identity(
            "/usr/local/bin/cua-driver",
            &home,
            Some("driver-daemon"),
        )
        .is_none());
        for attribution in [Some("caller"), Some("host"), None] {
            assert!(direct_capture_evidence_store_for_identity(
                "/Applications/CuaDriver.app/Contents/MacOS/cua-driver",
                &home,
                attribution,
            )
            .is_none());
        }
        std::fs::remove_dir_all(home).expect("remove test home");
    }

    #[test]
    fn explicit_probe_resolves_one_evidence_transition() {
        let home =
            std::env::temp_dir().join(format!("cua-direct-capture-test-{}", uuid::Uuid::new_v4()));
        let store = release_evidence_store(&home);

        assert!(resolve_direct_capture_verification(
            Some(&store),
            Some(DirectCaptureProbeResult::Ready),
            true,
        )
        .expect("record evidence")
        .is_some());
        assert!(store.records_consent_alert());
        assert!(
            resolve_direct_capture_verification(Some(&store), None, false)
                .expect("load evidence")
                .is_some()
        );
        assert!(store.records_consent_alert());
        assert!(resolve_direct_capture_verification(
            Some(&store),
            Some(DirectCaptureProbeResult::Ready),
            false,
        )
        .expect("record evidence")
        .is_some());
        assert!(!store.records_consent_alert());
        assert_eq!(
            resolve_direct_capture_verification(
                Some(&store),
                Some(DirectCaptureProbeResult::Unavailable),
                true,
            )
            .expect("clear evidence"),
            None
        );
        assert!(store.load().is_none());
        assert_eq!(
            resolve_direct_capture_verification(None, Some(DirectCaptureProbeResult::Ready), true)
                .expect_err("missing-store error")["code"],
            "direct_capture_verification_store_unavailable"
        );
        std::fs::remove_dir_all(home).expect("remove test home");
    }

    #[test]
    fn failed_record_and_clear_returns_only_error() {
        use std::os::unix::fs::PermissionsExt as _;

        let home =
            std::env::temp_dir().join(format!("cua-direct-capture-test-{}", uuid::Uuid::new_v4()));
        let store = release_evidence_store(&home);
        store.record_now(true).expect("record prior evidence");
        let state_directory = home.join(".cua-driver");
        std::fs::set_permissions(&state_directory, std::fs::Permissions::from_mode(0o500))
            .expect("make evidence directory read-only");

        let result = resolve_direct_capture_verification(
            Some(&store),
            Some(DirectCaptureProbeResult::Ready),
            true,
        );

        std::fs::set_permissions(&state_directory, std::fs::Permissions::from_mode(0o700))
            .expect("restore evidence directory permissions");
        assert_eq!(
            result.expect_err("record and clear must fail")["code"],
            "direct_capture_verification_store_failed"
        );
        assert!(store.load().is_some());
        std::fs::remove_dir_all(home).expect("remove test home");
    }

    #[test]
    fn read_only_checks_never_run_the_prompt_capable_direct_capture_probe() {
        assert!(!should_probe_direct_capture(false, false, true));
        assert!(!should_probe_direct_capture(false, true, true));
        assert!(!should_probe_direct_capture(true, false, true));
        assert!(should_probe_direct_capture(true, true, true));
    }

    #[test]
    fn direct_host_runtime_cannot_raise_permission_prompts() {
        let _guard = env_lock();
        let original = swap_env(cua_driver_core::EMBEDDED_ENV, None);
        assert!(
            should_prompt_permissions(true, false),
            "standalone Cua-owned runtime retains its explicit prompt path"
        );
        assert!(
            !should_prompt_permissions(true, true),
            "direct host-owned runtime must force read-only permission checks"
        );
        restore_env(cua_driver_core::EMBEDDED_ENV, original);
    }

    #[test]
    fn direct_runtime_reports_host_attribution() {
        let _guard = env_lock();
        let original = swap_env(cua_driver_core::EMBEDDED_ENV, None);
        let source = permission_source(true, None);
        assert_eq!(
            source.get("attribution").and_then(|value| value.as_str()),
            Some("host")
        );
        assert_eq!(
            source
                .get("direct_runtime")
                .and_then(serde_json::Value::as_bool),
            Some(true)
        );
        restore_env(cua_driver_core::EMBEDDED_ENV, original);
    }

    #[test]
    fn immutable_runtime_host_label_wins_over_process_environment() {
        let _guard = env_lock();
        let original_host = swap_env(
            cua_driver_core::HOST_BUNDLE_ID_ENV,
            Some("com.example.stale"),
        );
        let source = permission_source(true, Some("com.example.runtime"));
        assert_eq!(source["host_bundle_id"], "com.example.runtime");
        restore_env(cua_driver_core::HOST_BUNDLE_ID_ENV, original_host);
    }

    #[test]
    fn staged_prompt_never_runs_the_direct_capture_probe() {
        assert!(!should_probe_direct_capture(true, false, false));
        assert!(!should_probe_direct_capture(true, true, false));
    }

    #[tokio::test]
    async fn direct_capture_probe_returns_before_a_hung_probe() {
        let result = run_direct_capture_probe(
            std::time::Duration::from_millis(10),
            std::future::pending::<Result<bool, tokio::task::JoinError>>(),
        )
        .await;

        assert_eq!(result, DirectCaptureProbeResult::TimedOut);
        let (capturable, status, error) = result.response_fields();
        assert_eq!(capturable, None);
        assert_eq!(status, "timed_out");
        assert_eq!(error.unwrap()["code"], "direct_capture_probe_timed_out");
    }

    #[tokio::test]
    async fn direct_capture_probe_preserves_successful_results() {
        let ready = run_direct_capture_probe(
            std::time::Duration::from_secs(1),
            std::future::ready(Ok(true)),
        )
        .await;
        let unavailable = run_direct_capture_probe(
            std::time::Duration::from_secs(1),
            std::future::ready(Ok(false)),
        )
        .await;

        assert_eq!(ready, DirectCaptureProbeResult::Ready);
        assert_eq!(unavailable, DirectCaptureProbeResult::Unavailable);
    }

    /// #4802: a host shell that starts the bundle daemon and exits leaves it
    /// with ppid 1, but macOS still charges it to the host app.
    #[test]
    fn only_its_own_responsible_process_is_the_driver_daemon() {
        let bundle = Some("com.trycua.driver");
        assert_eq!(
            tcc_identity(bundle, 500, Some(500)),
            TccIdentity::DriverDaemon("com.trycua.driver")
        );
        assert_eq!(
            tcc_identity(bundle, 500, Some(42)),
            TccIdentity::ResponsibleApp(42)
        );
        assert_eq!(tcc_identity(bundle, 500, None), TccIdentity::Unknown);
        assert_eq!(
            tcc_identity(None, 500, Some(500)),
            TccIdentity::OwnExecutable
        );
        assert_eq!(
            tcc_identity(None, 500, Some(42)),
            TccIdentity::ResponsibleApp(42)
        );
    }

    #[test]
    fn caller_note_names_the_app_whose_grants_apply() {
        let note = caller_note(
            TccIdentity::ResponsibleApp(42),
            "com.example.host",
            "/Applications/CuaDriver.app/Contents/MacOS/cua-driver",
        );
        assert!(note.contains("com.example.host"), "{note}");
        assert!(note.contains("cua-driver stop"), "{note}");
        let note = caller_note(TccIdentity::OwnExecutable, "", "/usr/local/bin/cua-driver");
        assert!(note.contains("/usr/local/bin/cua-driver"), "{note}");
    }

    #[test]
    fn the_kernel_reports_this_process_and_its_executable() {
        let pid = unsafe { libc::getpid() };
        assert!(responsible_pid().is_some());
        let exe = crate::windows::executable_for_pid(pid).expect("own executable");
        assert_eq!(
            std::fs::canonicalize(exe).unwrap(),
            std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap()
        );
    }

    #[test]
    fn disclaim_env_var_alone_does_not_grant_daemon_attribution() {
        // The disclaim env var is caller-controlled, so on its own it must not
        // make `check_permissions` claim the booleans reflect the daemon's TCC
        // identity. Daemon attribution additionally requires the binary to live
        // inside the code-signed `CuaDriver.app` bundle — the test runner does
        // not, so even with the env var present we must fail closed to "caller".
        let _guard = env_lock();
        let name = cua_driver_core::RESPONSIBILITY_DISCLAIMED_ENV;
        let original = swap_env(name, Some("1"));
        let embedded = swap_env(cua_driver_core::EMBEDDED_ENV, None);

        let source = permission_source(false, None);
        assert_eq!(
            source.get("attribution").and_then(|v| v.as_str()),
            Some("caller"),
            "env-var presence alone must not yield daemon attribution"
        );

        restore_env(cua_driver_core::EMBEDDED_ENV, embedded);
        restore_env(name, original);
    }

    #[test]
    fn embedded_mode_reports_host_attribution() {
        let _guard = env_lock();
        let embedded = swap_env(cua_driver_core::EMBEDDED_ENV, Some("1"));
        let host = swap_env(
            cua_driver_core::HOST_BUNDLE_ID_ENV,
            Some("com.example.host"),
        );

        let source = permission_source(false, None);
        assert_eq!(
            source.get("attribution").and_then(|v| v.as_str()),
            Some("host"),
        );
        assert_eq!(
            source.get("host_bundle_id").and_then(|v| v.as_str()),
            Some("com.example.host"),
        );
        assert_eq!(source.get("embedded").and_then(|v| v.as_bool()), Some(true));

        restore_env(cua_driver_core::HOST_BUNDLE_ID_ENV, host);
        restore_env(cua_driver_core::EMBEDDED_ENV, embedded);
    }

    #[test]
    fn embedded_plus_disclaim_env_never_yields_daemon_attribution() {
        // Both caller-controlled env vars together must still not produce
        // "driver-daemon" — embedded mode may only DOWNGRADE attribution.
        let _guard = env_lock();
        let embedded = swap_env(cua_driver_core::EMBEDDED_ENV, Some("1"));
        let disclaim = swap_env(cua_driver_core::RESPONSIBILITY_DISCLAIMED_ENV, Some("1"));

        let source = permission_source(false, None);
        assert_eq!(
            source.get("attribution").and_then(|v| v.as_str()),
            Some("host"),
        );

        restore_env(cua_driver_core::RESPONSIBILITY_DISCLAIMED_ENV, disclaim);
        restore_env(cua_driver_core::EMBEDDED_ENV, embedded);
    }

    #[test]
    fn accessibility_summary_distinguishes_per_app_from_all_apps_and_none() {
        assert_eq!(
            accessibility_summary_line(AccessibilityScope::AllApps),
            "✅ Accessibility: granted."
        );
        assert_eq!(
            accessibility_summary_line(AccessibilityScope::PerApp),
            "✅ Accessibility: granted (per-app only)."
        );
        assert_eq!(
            accessibility_summary_line(AccessibilityScope::None),
            "❌ Accessibility: NOT granted."
        );
        assert!(PER_APP_ACCESSIBILITY_NOTE.contains("System & App Protection Override"));
    }

    #[tokio::test]
    async fn check_permissions_emits_consistent_accessibility_scope() {
        let tool = CheckPermissionsTool::new(Arc::new(ToolState::new(false, false, None)));
        let result = tool.invoke(serde_json::json!({ "prompt": false })).await;
        let structured = result
            .structured_content
            .expect("check_permissions structured output");
        let granted = structured["accessibility"]
            .as_bool()
            .expect("accessibility bool");
        let scope_str = structured["accessibility_scope"]
            .as_str()
            .expect("accessibility_scope string");
        let scope: AccessibilityScope =
            serde_json::from_value(serde_json::json!(scope_str)).expect("valid scope");
        assert_eq!(granted, scope.is_granted());
    }
}

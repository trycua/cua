// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What macOS lets this process do, and whose grants those are.

use std::{future::Future, path::Path, time::Duration};

use cua_driver_core::os::{PermissionReport, PermissionRequest};

use super::answer::{
    self, DirectCapture, DirectCaptureVerification, EvidenceFault, MacPermissions, TccIdentity,
    TccSource,
};
use super::status::{
    accessibility_scope, current_status, input_monitoring_granted, request_next_missing,
    screen_recording_granted,
};
use crate::{
    health_report::application_bundle_identifier_for_pid, os::State,
    permission_observation::DirectCaptureEvidenceStore,
};

/// LaunchServices-hosted permission entrypoint. This is deliberately
/// not registered as an agent tool or exposed on the daemon socket: the
/// standalone `permissions grant` / `permissions status` commands launch the
/// app bundle so the answer (and any macOS prompt) belongs to the app, and
/// macOS owns the actual approval UI. `prompt: false` only reads.
pub async fn request_from_launchservices_host(
    prompt: bool,
    probe_capture: bool,
) -> PermissionReport {
    let request = PermissionRequest {
        prompt,
        probe_capture,
    };
    permissions(&State::new(false, false, None), request).await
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
    identity: &TccIdentity,
) -> Option<DirectCaptureEvidenceStore> {
    if !matches!(identity, TccIdentity::DriverDaemon(_)) {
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

fn current_direct_capture_evidence_store(
    identity: &TccIdentity,
) -> Option<DirectCaptureEvidenceStore> {
    let home = std::env::var_os("HOME")?;
    direct_capture_evidence_store_for_identity(&current_executable(), Path::new(&home), identity)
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
    identity: &TccIdentity,
    own_responsible: bool,
) -> Option<DirectCaptureEvidenceStore> {
    if !own_responsible {
        return None;
    }
    direct_capture_evidence_store_for_identity(executable, home, identity)
}

/// [`consent_evidence_store_for_identity`] for the running process.
pub(crate) fn driver_daemon_direct_capture_evidence_store() -> Option<DirectCaptureEvidenceStore> {
    let home = std::env::var_os("HOME")?;
    let source = permission_source(false, None);
    consent_evidence_store_for_identity(
        &current_executable(),
        Path::new(&home),
        &source.identity,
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
    if crate::capture_owner::claim().is_err() {
        // This process uses the fallback, so probe that route too.
        return crate::capture::screenshot_display_image().is_ok();
    }
    crate::capture::capture_probe_frame()
}

const DIRECT_CAPTURE_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

async fn run_direct_capture_probe<F>(timeout: Duration, probe: F) -> DirectCapture
where
    F: Future<Output = Result<bool, tokio::task::JoinError>>,
{
    match tokio::time::timeout(timeout, probe).await {
        Ok(Ok(true)) => DirectCapture::Ready,
        Ok(Ok(false)) => DirectCapture::Unavailable,
        Ok(Err(error)) => {
            tracing::warn!(%error, "direct ScreenCaptureKit capability probe failed");
            DirectCapture::Failed
        }
        Err(_) => DirectCapture::TimedOut,
    }
}

async fn bounded_screen_recording_capturable() -> DirectCapture {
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

pub(crate) fn should_prompt_permissions(requested: bool, host_owns_permission_ux: bool) -> bool {
    requested && !cua_driver_core::embedded_mode() && !host_owns_permission_ux
}

fn resolve_direct_capture_verification(
    store: Option<&DirectCaptureEvidenceStore>,
    capture: DirectCapture,
    consent_alert_raised: bool,
) -> Result<Option<DirectCaptureVerification>, EvidenceFault> {
    match capture {
        DirectCapture::NotChecked | DirectCapture::BlockedByScreenRecording => {
            Ok(store.and_then(DirectCaptureEvidenceStore::load))
        }
        DirectCapture::Ready => {
            let store = store.ok_or(EvidenceFault::NoStore)?;
            let recorded = store.record_now(consent_alert_raised);
            recorded.map(Some).map_err(|error| {
                EvidenceFault::Store(match store.clear() {
                    Ok(()) => error,
                    Err(clear_error) => {
                        format!("{error}; clear prior direct-capture verification: {clear_error}")
                    }
                })
            })
        }
        DirectCapture::Unavailable | DirectCapture::TimedOut | DirectCapture::Failed => {
            let cleared = store.map_or(Ok(()), DirectCaptureEvidenceStore::clear);
            cleared.map(|()| None).map_err(EvidenceFault::Store)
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
) -> TccSource {
    let pid = unsafe { libc::getpid() };
    let executable = current_executable();
    let responsible_pid = responsible_pid();
    let responsible_executable = responsible_pid.and_then(crate::windows::executable_for_pid);
    let responsible_bundle_id =
        responsible_pid.and_then(|pid| application_bundle_identifier_for_pid(pid as u32));
    let bundle_id = driver_bundle_id_for_executable(&executable);
    // Embedded mode: the driver is a child in a host app's responsibility
    // chain, so the probes already answer for the host's TCC identity.
    // This branch only ever downgrades attribution (host, never
    // driver-daemon), so the caller-controlled env var can't spoof an
    // elevated identity. The host's bundle id is advisory, not a trust signal.
    let embedded = cua_driver_core::embedded_mode();
    let identity = if host_owns_permission_ux || embedded {
        TccIdentity::Host {
            bundle_id: configured_host_bundle_id
                .map(str::to_owned)
                .or_else(|| std::env::var(cua_driver_core::HOST_BUNDLE_ID_ENV).ok())
                .unwrap_or_default(),
            embedded,
        }
    } else {
        // Daemon attribution needs both non-spoofable signals: the kernel names
        // this process as its own responsible process, and it runs from inside
        // the code-signed `CuaDriver.app` bundle.
        tcc_identity(bundle_id, pid, responsible_pid)
    };
    TccSource {
        identity,
        pid,
        parent_pid: unsafe { libc::getppid() },
        responsible_pid,
        responsible_executable,
        responsible_bundle_id,
        executable,
        bundle_id,
        disclaimed: std::env::var_os(cua_driver_core::RESPONSIBILITY_DISCLAIMED_ENV).is_some(),
    }
}

pub(crate) async fn permissions(state: &State, request: PermissionRequest) -> PermissionReport {
    // Public calls default to read-only inspection. Only the
    // LaunchServices-hosted setup route asks for a prompt, and embedded mode
    // never raises one: the host owns the grant flow. This and the startup gate
    // are the only `request_*` call sites.
    let should_prompt = should_prompt_permissions(request.prompt, state.host_owns_permission_ux);
    if should_prompt {
        // One permission per call, Accessibility first. Asking for both
        // at once made macOS drop the Screen Recording prompt, leaving
        // Cua Driver out of that list. Callers ask again once
        // Accessibility is on.
        let _ = request_next_missing(current_status());
    }
    let accessibility = accessibility_scope();
    let screen_recording = screen_recording_granted();
    // The probe's capture raises Tahoe's separate private-window-picker bypass
    // consent, so a read-only call never runs it. The explicit grant path
    // explains the dialog first, and verifies the result.
    let direct_capture =
        if should_probe_direct_capture(should_prompt, screen_recording, request.probe_capture) {
            bounded_screen_recording_capturable().await
        } else if should_prompt && !screen_recording {
            DirectCapture::BlockedByScreenRecording
        } else {
            DirectCapture::NotChecked
        };
    let source = permission_source(
        state.host_owns_permission_ux,
        state.host_bundle_id.as_deref(),
    );
    let store = current_direct_capture_evidence_store(&source.identity);
    let raised = probe_raised_own_consent_alert();
    answer::report(MacPermissions {
        accessibility,
        screen_recording,
        input_monitoring: input_monitoring_granted(),
        secure_event_input: crate::input::diagnostics::secure_event_input_enabled(),
        direct_capture,
        verification: resolve_direct_capture_verification(store.as_ref(), direct_capture, raised),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::protocol::ToolResult;

    const DAEMON: TccIdentity = TccIdentity::DriverDaemon("com.trycua.driver");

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
            &DAEMON,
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
            &DAEMON,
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
            &DAEMON,
        )
        .is_none());
        let host = TccIdentity::Host {
            bundle_id: String::new(),
            embedded: true,
        };
        for identity in [TccIdentity::ResponsibleApp(42), host, TccIdentity::Unknown] {
            assert!(direct_capture_evidence_store_for_identity(
                "/Applications/CuaDriver.app/Contents/MacOS/cua-driver",
                &home,
                &identity,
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

        assert!(
            resolve_direct_capture_verification(Some(&store), DirectCapture::Ready, true,)
                .expect("record evidence")
                .is_some()
        );
        assert!(store.records_consent_alert());
        assert!(resolve_direct_capture_verification(
            Some(&store),
            DirectCapture::NotChecked,
            false
        )
        .expect("load evidence")
        .is_some());
        assert!(store.records_consent_alert());
        assert!(
            resolve_direct_capture_verification(Some(&store), DirectCapture::Ready, false,)
                .expect("record evidence")
                .is_some()
        );
        assert!(!store.records_consent_alert());
        assert_eq!(
            resolve_direct_capture_verification(Some(&store), DirectCapture::Unavailable, true,)
                .expect("clear evidence"),
            None
        );
        assert!(store.load().is_none());
        assert_eq!(
            resolve_direct_capture_verification(None, DirectCapture::Ready, true)
                .expect_err("missing-store error"),
            EvidenceFault::NoStore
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

        let result = resolve_direct_capture_verification(Some(&store), DirectCapture::Ready, true);

        std::fs::set_permissions(&state_directory, std::fs::Permissions::from_mode(0o700))
            .expect("restore evidence directory permissions");
        assert!(matches!(result, Err(EvidenceFault::Store(_))));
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
        assert!(matches!(
            source.identity,
            TccIdentity::Host {
                embedded: false,
                ..
            }
        ));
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
        assert!(matches!(
            source.identity,
            TccIdentity::Host { bundle_id, .. } if bundle_id == "com.example.runtime"
        ));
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

        assert_eq!(result, DirectCapture::TimedOut);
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

        assert_eq!(ready, DirectCapture::Ready);
        assert_eq!(unavailable, DirectCapture::Unavailable);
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
        assert!(
            !matches!(
                source.identity,
                TccIdentity::DriverDaemon(_) | TccIdentity::Host { .. }
            ),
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
            source.identity,
            TccIdentity::Host {
                bundle_id: "com.example.host".into(),
                embedded: true,
            }
        );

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
        assert!(matches!(source.identity, TccIdentity::Host { .. }));

        restore_env(cua_driver_core::RESPONSIBILITY_DISCLAIMED_ENV, disclaim);
        restore_env(cua_driver_core::EMBEDDED_ENV, embedded);
    }

    #[tokio::test]
    async fn a_read_only_check_probes_nothing_and_keeps_the_scope() {
        let request = PermissionRequest {
            prompt: false,
            probe_capture: true,
        };
        let state = State::new(false, false, None);
        let found = ToolResult::from(permissions(&state, request).await);
        let found = found.structured_content.unwrap();
        assert_eq!(found["direct_capture_status"], "not_checked");
        assert_eq!(
            found["accessibility"],
            found["accessibility_scope"] != "none"
        );
    }
}

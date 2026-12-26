// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Low-level TCC permission status probes.
//!
//! Mirrors Swift `Permissions.currentStatus()` / `Permissions.requestAccessibility()`
//! / `Permissions.requestScreenRecording()` — bare booleans, no UI.  Used by
//! both the `check_permissions` MCP tool and the startup permissions gate
//! (`super::gate`).

/// Scope of the current process's macOS Accessibility TCC grant.
///
/// On macOS 27.3+, Apple split Accessibility into all-applications trust and
/// per-application trust ("Choose Apps" under System & App Protection
/// Override). Bare `AXIsProcessTrusted()` returns `true` for both. Probing
/// `AXIsProcessTrustedWithOptions` with
/// `kAXTrustedCheckOptionTargetBundleIdentifier = kAXTrustedCheckTargetAllApplications`
/// distinguishes them using public `HIServices` symbols without touching
/// private TCC APIs.
///
/// On macOS versions earlier than 27.3 (where those symbols are not exported),
/// trust is binary: [`Self::AllApps`] when `AXIsProcessTrusted()` is `true`,
/// otherwise [`Self::None`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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

    /// Map this macOS Accessibility trust scope into the platform-neutral
    /// refusal scope carried by `cua_driver_core::background_input`.
    pub(crate) const fn to_denied_scope(
        self,
    ) -> cua_driver_core::background_input::AccessibilityDeniedScope {
        use cua_driver_core::background_input::AccessibilityDeniedScope;
        match self {
            Self::AllApps => AccessibilityDeniedScope::AllApps,
            Self::PerApp => AccessibilityDeniedScope::PerApp,
            Self::None => AccessibilityDeniedScope::None,
        }
    }
}

/// Snapshot of which TCC grants are active for the current process.
///
/// Field naming matches the JSON shape used by the `check_permissions`
/// MCP tool: `accessibility` + `screen_recording`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PermissionsStatus {
    pub accessibility: bool,
    #[serde(rename = "screen_recording")]
    pub screen_recording: bool,
}

impl PermissionsStatus {
    /// True when **both** required TCC grants are active.
    pub fn all_granted(self) -> bool {
        self.accessibility && self.screen_recording
    }
}

/// Read the live TCC status for both required grants.  Cheap to call
/// repeatedly — both probes are quick C-level calls into the system
/// TCC daemon.
///
/// Mirrors Swift `Permissions.currentStatus()`.  Difference: Swift uses
/// `SCShareableContent.excludingDesktopWindows` (ScreenCaptureKit) for
/// the screen recording probe, which is unavailable from Rust without
/// large bindings.  `CGPreflightScreenCaptureAccess` is Apple's
/// documented preflight API for the same grant and is accurate on
/// macOS 11+.
pub fn current_status() -> PermissionsStatus {
    PermissionsStatus {
        accessibility: accessibility_granted(),
        screen_recording: screen_recording_granted(),
    }
}

/// Live AX trust state — `AXIsProcessTrusted()`.
///
/// On macOS 27.3+, this returns `true` for both all-application trust and
/// per-application ("Choose Apps") trust. Use [`accessibility_scope`] to
/// distinguish them.
pub fn accessibility_granted() -> bool {
    unsafe { crate::ax::bindings::AXIsProcessTrusted() }
}

#[derive(Clone, Copy)]
struct TargetTrustSymbols {
    /// `kAXTrustedCheckOptionTargetBundleIdentifier` (`CFStringRef` constant).
    target_bundle_id_key: core_foundation::string::CFStringRef,
    /// `kAXTrustedCheckTargetAllApplications` (`CFStringRef` constant).
    all_applications_value: core_foundation::string::CFStringRef,
}

// SAFETY: Both pointers are immutable global `CFStringRef` constants exported
// by Apple's `HIServices` framework for the lifetime of the process.
unsafe impl Send for TargetTrustSymbols {}
unsafe impl Sync for TargetTrustSymbols {}

/// Resolve macOS 27.3+ `HIServices` per-target trust constants dynamically so
/// the same binary runs cleanly on macOS < 27.3.
///
/// Only the constant symbol pointers are cached — never the live TCC trust
/// verdict (which can change at any time).
fn target_trust_symbols() -> Option<TargetTrustSymbols> {
    static SYMBOLS: std::sync::OnceLock<Option<TargetTrustSymbols>> = std::sync::OnceLock::new();
    *SYMBOLS.get_or_init(|| unsafe {
        let target_bundle_id_key =
            load_cfstring_constant(c"kAXTrustedCheckOptionTargetBundleIdentifier")?;
        let all_applications_value =
            load_cfstring_constant(c"kAXTrustedCheckTargetAllApplications")?;
        Some(TargetTrustSymbols {
            target_bundle_id_key,
            all_applications_value,
        })
    })
}

/// Load an `extern CFStringRef const` global constant from the loaded
/// frameworks. `dlsym` returns the address of the global variable holding the
/// `CFStringRef`, so we dereference it once after checking both pointers.
unsafe fn load_cfstring_constant(
    symbol: &std::ffi::CStr,
) -> Option<core_foundation::string::CFStringRef> {
    let slot = libc::dlsym(libc::RTLD_DEFAULT, symbol.as_ptr())
        as *const core_foundation::string::CFStringRef;
    if slot.is_null() {
        return None;
    }
    let value = *slot;
    if value.is_null() {
        return None;
    }
    Some(value)
}

/// Probe whether this process is trusted for all applications on macOS 27.3+
/// with `kAXTrustedCheckOptionPrompt = false` (strictly read-only).
/// Returns `None` on macOS < 27.3 where the per-target symbols do not exist.
fn probe_all_apps_accessibility() -> Option<bool> {
    use core_foundation::base::TCFType;
    use core_foundation::boolean::CFBoolean;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::string::CFString;

    let symbols = target_trust_symbols()?;
    let prompt_key = CFString::new("AXTrustedCheckOptionPrompt");
    let prompt_val = CFBoolean::false_value();
    let target_key = unsafe { CFString::wrap_under_get_rule(symbols.target_bundle_id_key) };
    let all_apps = unsafe { CFString::wrap_under_get_rule(symbols.all_applications_value) };
    let options = CFDictionary::from_CFType_pairs(&[
        (prompt_key.as_CFType(), prompt_val.as_CFType()),
        (target_key.as_CFType(), all_apps.as_CFType()),
    ]);
    Some(unsafe {
        crate::ax::bindings::AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef())
    })
}

/// Combine bare `AXIsProcessTrusted()` with the optional macOS 27.3+
/// `kAXTrustedCheckTargetAllApplications` probe (`None` on macOS < 27.3).
pub(crate) fn classify_accessibility_scope(
    any_trusted: bool,
    all_apps_trusted: Option<bool>,
) -> AccessibilityScope {
    match (any_trusted, all_apps_trusted) {
        (_, Some(true)) | (true, None) => AccessibilityScope::AllApps,
        (true, Some(false)) => AccessibilityScope::PerApp,
        (false, Some(false) | None) => AccessibilityScope::None,
    }
}

/// Live Accessibility trust scope (`all_apps`, `per_app`, or `none`).
///
/// On macOS 27.3+ with all-applications trust, this completes in a single
/// `AXIsProcessTrustedWithOptions` call. When all-applications trust is false,
/// it checks bare `AXIsProcessTrusted()` to distinguish per-app ("Choose Apps")
/// access from no access.
pub fn accessibility_scope() -> AccessibilityScope {
    match probe_all_apps_accessibility() {
        Some(true) => AccessibilityScope::AllApps,
        all_apps_trusted => classify_accessibility_scope(accessibility_granted(), all_apps_trusted),
    }
}

/// Live Screen Recording grant state — `CGPreflightScreenCaptureAccess()`.
///
/// This is the only probe.  Earlier versions fell back to
/// `!all_windows().is_empty()` when preflight returned false, on the
/// theory that `CGWindowListCopyWindowInfo` returning real windows
/// implied the grant was active.  That theory is wrong:
/// `CGWindowListCopyWindowInfo` returns window IDs and bounds for **any**
/// process without requiring the Screen Recording grant — only window
/// titles are gated.  The fallback therefore returned `true` on any
/// populated desktop regardless of grant state, which (a) made
/// `check_permissions` report a false positive after `tccutil reset
/// ScreenCapture com.trycua.driver`, and (b) short-circuited the
/// startup permissions gate's prompt for users who had never granted SR.
static SCREEN_RECORDING_GRANTED_CACHE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn screen_recording_granted_cached_with(
    cache: &std::sync::atomic::AtomicBool,
    probe: impl FnOnce() -> bool,
) -> bool {
    use std::sync::atomic::Ordering;
    if cache.load(Ordering::Acquire) {
        return true;
    }
    let granted = probe();
    if granted {
        cache.store(true, Ordering::Release);
    }
    granted
}

pub fn screen_recording_granted() -> bool {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
    }
    let granted = unsafe { CGPreflightScreenCaptureAccess() };
    SCREEN_RECORDING_GRANTED_CACHE.store(granted, std::sync::atomic::Ordering::Release);
    granted
}

/// Cached Screen Recording preflight for hot-path coordinate checks.
///
/// Once macOS reports the grant as active it does not revoke it mid-process
/// without restarting the app, so caching a positive result avoids repeating
/// `CGPreflightScreenCaptureAccess` on every pixel click. Negative results are
/// never cached so a newly granted permission is observed immediately, and live
/// calls to [`screen_recording_granted`] keep the cached bit in sync.
pub(crate) fn screen_recording_granted_cached() -> bool {
    screen_recording_granted_cached_with(&SCREEN_RECORDING_GRANTED_CACHE, screen_recording_granted)
}

/// Silent Input Monitoring preflight. Listening to input needs this grant;
/// posting events and the startup gate do not.
pub fn input_monitoring_granted() -> bool {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGPreflightListenEventAccess() -> bool;
    }
    unsafe { CGPreflightListenEventAccess() }
}

/// Raise the Accessibility TCC prompt if not yet granted.  No-op when
/// already active.  Mirrors Swift `Permissions.requestAccessibility()`.
pub fn request_accessibility() -> bool {
    use core_foundation::base::TCFType;
    use core_foundation::boolean::CFBoolean;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::string::CFString;

    let key = CFString::new("AXTrustedCheckOptionPrompt");
    let val = CFBoolean::true_value();
    let options = CFDictionary::from_CFType_pairs(&[(key.as_CFType(), val.as_CFType())]);
    unsafe { crate::ax::bindings::AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef()) }
}

/// Raise the Screen Recording prompt if not yet granted, and make sure Cua
/// Driver shows up in System Settings' Screen & System Audio Recording list.
///
/// `CGRequestScreenCaptureAccess` alone was not enough: on macOS 15 and later
/// the app was sometimes missing from the list (CUA-3660), so a newcomer had
/// to find it with "+". Two things caused it. The request fired back to back
/// with the Accessibility one, and macOS shows one prompt at a time and
/// dropped the second. And the requesting process exited right away, before
/// the system had recorded the request. This now:
///
/// 1. is only called once Accessibility is settled (see
///    [`next_request`] — never both at once);
/// 2. calls `CGRequestScreenCaptureAccess`, then asks ScreenCaptureKit for
///    the shareable content. That query goes through the same Screen
///    Recording check and puts the app in the list even when the prompt is
///    not shown. It never captures a frame, so it does not raise the
///    separate "bypass the private window picker" consent;
/// 3. waits (bounded) for that query to answer before returning, so a
///    short-lived caller doesn't exit first.
pub fn request_screen_recording() -> bool {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGRequestScreenCaptureAccess() -> bool;
    }
    let granted = unsafe { CGRequestScreenCaptureAccess() };
    if !granted {
        register_with_screen_capture_kit(std::time::Duration::from_secs(5));
    }
    granted
}

/// Touch ScreenCaptureKit's shareable-content query so macOS lists this app
/// under Screen & System Audio Recording. Bounded: returns after `timeout`
/// even if the query never answers.
fn register_with_screen_capture_kit(timeout: std::time::Duration) {
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("cua-sr-register".into())
        .spawn(move || {
            let _ = screencapturekit::prelude::SCShareableContent::get();
            let _ = tx.send(());
        });
    if spawned.is_ok() {
        let _ = rx.recv_timeout(timeout);
    }
}

/// Which permission to ask macOS for next, one at a time: Accessibility
/// while it is off; Screen Recording only once Accessibility is on.
pub fn next_request(status: PermissionsStatus) -> Option<super::gate::MissingPermission> {
    super::guide::next_request(status, false, false)
}

/// Ask macOS for the next missing permission only (see [`next_request`]).
/// Returns which one was asked for.
pub fn request_next_missing(status: PermissionsStatus) -> Option<super::gate::MissingPermission> {
    let next = next_request(status)?;
    match next {
        super::gate::MissingPermission::Accessibility => {
            let _ = request_accessibility();
        }
        super::gate::MissingPermission::ScreenRecording => {
            let _ = request_screen_recording();
        }
    }
    Some(next)
}

#[cfg(test)]
mod tests {
    #[test]
    fn screen_recording_granted_cache_only_caches_positive_grant() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let cache = AtomicBool::new(false);
        let mut probes = 0usize;
        assert!(!super::screen_recording_granted_cached_with(&cache, || {
            probes += 1;
            false
        }));
        assert!(!cache.load(Ordering::Acquire), "false must never be cached");
        assert!(super::screen_recording_granted_cached_with(&cache, || {
            probes += 1;
            true
        }));
        assert!(cache.load(Ordering::Acquire));
        assert!(super::screen_recording_granted_cached_with(&cache, || {
            panic!("positive grant must be served from cache")
        }));
        assert_eq!(probes, 2);
    }
    use super::*;

    #[test]
    fn classify_accessibility_scope_covers_all_combinations() {
        // macOS 27.3+ (all-apps probe available)
        assert_eq!(
            classify_accessibility_scope(true, Some(true)),
            AccessibilityScope::AllApps
        );
        assert_eq!(
            classify_accessibility_scope(false, Some(true)),
            AccessibilityScope::AllApps
        );
        assert_eq!(
            classify_accessibility_scope(true, Some(false)),
            AccessibilityScope::PerApp
        );
        assert_eq!(
            classify_accessibility_scope(false, Some(false)),
            AccessibilityScope::None
        );

        // macOS < 27.3 (per-target symbols unavailable -> None)
        assert_eq!(
            classify_accessibility_scope(true, None),
            AccessibilityScope::AllApps
        );
        assert_eq!(
            classify_accessibility_scope(false, None),
            AccessibilityScope::None
        );
    }

    #[test]
    fn accessibility_scope_wire_strings_and_granted_flag_match() {
        let cases = [
            (AccessibilityScope::AllApps, true, "all_apps"),
            (AccessibilityScope::PerApp, true, "per_app"),
            (AccessibilityScope::None, false, "none"),
        ];
        for (scope, granted, wire) in cases {
            assert_eq!(scope.is_granted(), granted);
            assert_eq!(scope.as_str(), wire);
            assert_eq!(
                serde_json::to_value(scope).unwrap(),
                serde_json::json!(wire)
            );
            assert_eq!(
                serde_json::from_value::<AccessibilityScope>(serde_json::json!(wire)).unwrap(),
                scope
            );
        }
        use cua_driver_core::background_input::AccessibilityDeniedScope;
        assert_eq!(
            AccessibilityScope::AllApps.to_denied_scope(),
            AccessibilityDeniedScope::AllApps
        );
        assert_eq!(
            AccessibilityScope::PerApp.to_denied_scope(),
            AccessibilityDeniedScope::PerApp
        );
        assert_eq!(
            AccessibilityScope::None.to_denied_scope(),
            AccessibilityDeniedScope::None
        );
    }

    fn parse_macos_major_minor(version: &str) -> Option<(u32, u32)> {
        let mut parts = version.trim().split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next().unwrap_or("0").parse().ok()?;
        Some((major, minor))
    }

    fn current_macos_major_minor() -> Option<(u32, u32)> {
        let output = std::process::Command::new("/usr/bin/sw_vers")
            .arg("-productVersion")
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        parse_macos_major_minor(&String::from_utf8_lossy(&output.stdout))
    }

    #[test]
    fn load_cfstring_constant_returns_none_for_missing_symbol() {
        assert!(unsafe { load_cfstring_constant(c"cua_nonexistent_ax_symbol_for_test") }.is_none());
    }

    #[test]
    fn target_trust_symbols_resolve_on_macos_27_3_and_later() {
        let Some((major, minor)) = current_macos_major_minor() else {
            return;
        };
        if (major, minor) >= (27, 3) {
            assert!(
                target_trust_symbols().is_some(),
                "expected public HIServices per-target AX symbols on macOS {major}.{minor}"
            );
            assert!(
                probe_all_apps_accessibility().is_some(),
                "expected all-applications AX probe to run on macOS {major}.{minor}"
            );
        }
    }

    #[test]
    fn live_accessibility_scope_is_consistent_with_process_trust() {
        let scope = accessibility_scope();
        let any_trusted = accessibility_granted();
        assert_eq!(scope.is_granted(), any_trusted);
    }
}

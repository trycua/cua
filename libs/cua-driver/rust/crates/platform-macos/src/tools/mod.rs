// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! MCP tool implementations for macOS.

mod action_common;
mod agent_display;
pub(crate) mod backend;
mod bring_to_front;
mod calc_cell;
mod capture_binding;
mod check_permissions;
pub(crate) mod click;
mod clipboard;
mod cursor_tools;
pub(crate) mod desktop_pointer_guard;
mod drag;
pub(crate) mod get_desktop_state;
mod get_window_state;
pub(crate) mod health_report;
mod hover;
mod invoke_menu;
mod kill_app;
mod launch_app;
mod list_windows;
mod menu_equivalent;
mod menu_raise;
mod pixel_route;
mod popup;
mod press_key;
pub(crate) mod px_frame;
mod scroll;
mod set_value;
pub(crate) mod set_window_frame;
mod type_text;

use cua_driver_core::config_tools::{DriverConfig, SessionConfigRegistry};
use cua_driver_core::{
    tool::{handler, Tool, ToolRegistry},
    window_target::{PidOnlyWindowTargetGuard, WindowTargetCandidate, WindowTargetCandidates},
};
use std::sync::Arc;

use crate::{ax::snapshot::Snapshots, cursor::CursorRegistry};

/// Whether the kernel has `pid`. `EPERM` still proves the process exists.
fn process_exists(pid: i32) -> bool {
    pid > 0
        && (unsafe { libc::kill(pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

fn native_window_id(
    window_id: Option<u64>,
) -> Result<Option<u32>, cua_driver_core::protocol::ToolResult> {
    window_id.map(u32::try_from).transpose().map_err(|_| {
        cua_driver_core::protocol::ToolResult::error("window_id is out of range for macOS.")
    })
}

#[cfg(test)]
mod snapshot_window_id_tests {
    #[test]
    fn native_window_conversion_never_discards_high_bits() {
        assert_eq!(super::native_window_id(None).unwrap(), None);
        assert_eq!(
            super::native_window_id(Some(u32::MAX as u64)).unwrap(),
            Some(u32::MAX)
        );
        assert!(super::native_window_id(Some((1_u64 << 32) | 7)).is_err());
    }

    #[test]
    fn default_window_for_pid_in_picks_frontmost_visible_layer0_window_at_least_2x2() {
        let desc = |window_id, pid, layer, is_on_screen, width, height| {
            crate::windows::WindowDescription {
                window_id,
                pid,
                app_name: "App".into(),
                title: String::new(),
                bounds: crate::windows::WindowBounds {
                    x: 0.0,
                    y: 0.0,
                    width,
                    height,
                },
                layer,
                is_on_screen,
                alpha: 1.0,
            }
        };
        let windows = [
            desc(1, 99, 0, true, 500.0, 400.0),
            desc(2, 42, 8, true, 500.0, 400.0),
            desc(3, 42, 0, false, 500.0, 400.0),
            desc(4, 42, 0, true, 1.0, 400.0),
            desc(5, 42, 0, true, 500.0, 1.0),
            desc(6, 42, 0, true, 2.0, 2.0),
            desc(7, 42, 0, true, 800.0, 600.0),
        ];
        assert_eq!(super::default_window_for_pid_in(&windows, 42), Some(6));
        assert_eq!(super::default_window_for_pid_in(&windows, 7), None);
    }
}

fn pid_window_target_candidates(pid: i64) -> Vec<WindowTargetCandidate> {
    let Ok(pid) = i32::try_from(pid) else {
        return Vec::new();
    };
    let enumeration = crate::windows::pid_layer0_windows_with_space_snapshot(pid);
    let mut windows = enumeration.windows;
    crate::window_kind::classify(
        &mut windows,
        enumeration.current_space_id.is_some(),
        enumeration.all_descriptions.as_deref(),
    );
    if let Some(stamp) = &enumeration.cache_stamp {
        stamp.refresh();
    }
    window_target_candidates_for_pid(windows, pid)
}

/// Smallest edge, in points, of a window a pid-only action may mean. Below it
/// the window is a 0x0 or 1x1 helper surface, never a document or dialog.
const MIN_TARGET_EDGE_PT: f64 = 2.0;

/// Whether `window` is a window a pid-only action could mean: on screen and
/// of real size. LibreOffice's off-screen `VCL ImplGetDefaultWindow`, its
/// untitled off-screen helpers, and Chrome's closed omnibox popup are layer-0
/// windows WindowServer lists but no user can see, type into, or click.
fn is_visible_target(window: &crate::windows::WindowInfo) -> bool {
    window.is_on_screen
        && window.bounds.width >= MIN_TARGET_EDGE_PT
        && window.bounds.height >= MIN_TARGET_EDGE_PT
}

fn window_target_candidates_for_pid(
    windows: impl IntoIterator<Item = crate::windows::WindowInfo>,
    pid: i32,
) -> Vec<WindowTargetCandidate> {
    let mut windows: Vec<_> = windows
        .into_iter()
        .filter(|window| window.pid == pid)
        .collect();
    // A popup or an indicator is never what a call without a window means.
    if windows.iter().any(|window| window.kind.is_target()) {
        windows.retain(|window| window.kind.is_target());
    }
    // Only visible windows compete. When none is visible (the app is hidden,
    // its only window is minimized or on another Space) keep them all, so a
    // single real window still resolves and several still refuse.
    if windows.iter().any(is_visible_target) {
        windows.retain(is_visible_target);
    }
    windows
        .into_iter()
        .map(|window| WindowTargetCandidate {
            window_id: u64::from(window.window_id),
            transient_for: None,
            title: window.title,
            app_name: Some(window.app_name),
            is_on_screen: window.is_on_screen,
        })
        .collect()
}

#[cfg(test)]
mod pid_window_target_tests {
    use super::*;
    use cua_driver_core::window_target::{resolve_pid_window_target, PidWindowTargetResolution};

    fn window(window_id: u32, pid: i32) -> crate::windows::WindowInfo {
        crate::windows::WindowInfo {
            window_id,
            pid,
            app_name: "Editor".into(),
            title: format!("Document {window_id}"),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 640.0,
                height: 480.0,
            },
            layer: 0,
            z_index: Some(1),
            is_on_screen: true,
            current_space_id: None,
            on_current_space: None,
            space_ids: None,
            kind: Default::default(),
        }
    }

    #[test]
    fn same_pid_sibling_windows_are_ambiguous() {
        let candidates =
            window_target_candidates_for_pid([window(7, 42), window(8, 42), window(9, 99)], 42);
        assert!(matches!(
            resolve_pid_window_target(candidates),
            PidWindowTargetResolution::Ambiguous(windows)
                if windows.iter().map(|window| window.window_id).collect::<Vec<_>>() == [7, 8]
        ));
    }

    fn off_screen(
        mut window: crate::windows::WindowInfo,
        title: &str,
    ) -> crate::windows::WindowInfo {
        window.is_on_screen = false;
        window.title = title.into();
        window
    }

    #[test]
    fn off_screen_helpers_do_not_make_a_document_ambiguous() {
        // LibreOffice: the document plus `VCL ImplGetDefaultWindow` and an
        // untitled helper, both off screen (bench CDB-G03, CDB-S02).
        let candidates = window_target_candidates_for_pid(
            [
                window(1680, 42),
                off_screen(window(1679, 42), "VCL ImplGetDefaultWindow"),
                off_screen(window(1678, 42), ""),
            ],
            42,
        );
        assert!(matches!(
            resolve_pid_window_target(candidates),
            PidWindowTargetResolution::Resolved(window) if window.window_id == 1680
        ));
    }

    #[test]
    fn zero_size_windows_do_not_compete() {
        let mut helper = window(9, 42);
        helper.bounds.width = 0.0;
        helper.bounds.height = 0.0;
        let candidates = window_target_candidates_for_pid([window(7, 42), helper], 42);
        assert!(matches!(
            resolve_pid_window_target(candidates),
            PidWindowTargetResolution::Resolved(window) if window.window_id == 7
        ));
    }

    #[test]
    fn auxiliary_windows_do_not_make_a_document_ambiguous() {
        use cua_driver_contract::WindowKind::{ModalOrSheet, SharingIndicator, TransientPopup};
        let resolve = |kind| {
            let mut other = window(9, 42);
            other.kind = kind;
            let candidates = window_target_candidates_for_pid([other, window(7, 42)], 42);
            resolve_pid_window_target(candidates)
        };
        for kind in [SharingIndicator, TransientPopup] {
            assert!(matches!(
                resolve(kind),
                PidWindowTargetResolution::Resolved(window) if window.window_id == 7
            ));
        }
        assert!(matches!(
            resolve(ModalOrSheet),
            PidWindowTargetResolution::Ambiguous(_)
        ));
    }

    #[test]
    fn two_visible_documents_stay_ambiguous_despite_helpers() {
        let candidates = window_target_candidates_for_pid(
            [
                window(7, 42),
                window(8, 42),
                off_screen(window(9, 42), "VCL ImplGetDefaultWindow"),
            ],
            42,
        );
        assert!(matches!(
            resolve_pid_window_target(candidates),
            PidWindowTargetResolution::Ambiguous(windows)
                if windows.iter().map(|window| window.window_id).collect::<Vec<_>>() == [7, 8]
        ));
    }

    #[test]
    fn an_app_with_no_visible_window_keeps_its_windows() {
        // A hidden app or a minimized single window still resolves.
        let candidates = window_target_candidates_for_pid([off_screen(window(7, 42), "Doc")], 42);
        assert!(matches!(
            resolve_pid_window_target(candidates),
            PidWindowTargetResolution::Resolved(window) if window.window_id == 7
        ));
    }
}

/// The window a pid-only keyboard action means when several visible windows
/// remain: the app's key window (`AXFocusedWindow`), which is where AppKit
/// sends process-scoped key events anyway. `None` leaves the call refused.
fn pid_focused_window(pid: i64) -> Option<u64> {
    let pid = i32::try_from(pid).ok()?;
    crate::ax::bindings::focused_window_id_of_pid(pid).map(|window| u64::from(window.root))
}

fn pid_window_guarded<T: Tool + 'static>(
    tool: T,
    candidates: &WindowTargetCandidates,
) -> Box<dyn Tool> {
    Box::new(PidOnlyWindowTargetGuard::new(
        Box::new(tool),
        candidates.clone(),
    ))
}

/// [`pid_window_guarded`] for keyboard tools: when several visible windows
/// remain, a pid-only key goes to the app's key window, as AppKit would route
/// it, and the result names that window. Without a key window it still refuses.
fn pid_keyboard_guarded<T: Tool + 'static>(
    tool: T,
    candidates: &WindowTargetCandidates,
) -> Box<dyn Tool> {
    Box::new(
        PidOnlyWindowTargetGuard::new(Box::new(tool), candidates.clone())
            .with_fallback_resolver(Arc::new(pid_focused_window)),
    )
}

pub use check_permissions::{
    request_from_launchservices_host as request_permissions_from_launchservices_host,
    PERMISSIONS_HOST_REQUEST_ARG,
};

#[cfg(test)]
pub(crate) use check_permissions::consent_evidence_store_for_identity;
pub(crate) use check_permissions::{
    driver_daemon_direct_capture_evidence_store, embedded_host_is_responsible,
};
pub(crate) use health_report::current_bundle_identifier as main_bundle_identifier;
pub(crate) use health_report::sw_vers_product_version as macos_product_version;

/// The shared per-call delivery mode; see [`cua_driver_core::delivery`].
///
/// On macOS, `Foreground` briefly fronts the target window, acts, then
/// restores the prior frontmost (see
/// [`crate::input::skylight::with_foreground_assist`]). It is the only way
/// `click` reaches a foreground rung and is orthogonal to addressing
/// (`element_index` vs `x/y`, which selects AX vs pixel).
pub use cua_driver_core::delivery::DeliveryMode;

/// Convert a pure background-input refusal into the structured refusal result
/// shape shared by exact-target tools: `code`, `effect: "refused"`, the
/// requested target, and the safe next route when one exists. No actuator ran.
pub(crate) fn background_refusal_result(
    pid: i32,
    window_id: u32,
    refusal: &cua_driver_core::background_input::BackgroundRefusal,
) -> cua_driver_core::protocol::ToolResult {
    let mut structured = serde_json::json!({
        "code": refusal.code,
        "effect": "refused",
        "pid": pid,
        "window_id": window_id,
        "reason": refusal.reason,
    });
    if let Some(advice) = refusal.advice {
        structured["escalation"] = serde_json::json!({
            "recommended": advice,
            "reason": refusal.reason,
        });
    }
    cua_driver_core::protocol::ToolResult::error(format!(
        "Background input refused ({}): {}",
        refusal.code, refusal.reason
    ))
    .with_structured(structured)
}

/// Structured `element_disabled` refusal: the control reported
/// `AXEnabled=false` immediately before dispatch and nothing was sent.
///
/// Some controls (menu and toolbar items) are disabled only while their app is
/// in the background, so a background call into an app that is not frontmost
/// gets a foreground escalation. Otherwise fronting cannot help.
pub(crate) fn element_disabled_result(
    pid: i32,
    window_id: u32,
    disabled: &crate::input::ax_actions::ElementDisabled,
    foreground: bool,
) -> cua_driver_core::protocol::ToolResult {
    let suggest_foreground = !foreground && crate::apps::frontmost_pid() != Some(pid);
    disabled_refusal(pid, window_id, disabled, suggest_foreground)
}

/// The `element_disabled` refusal for a dispatch error that is an
/// [`crate::input::ax_actions::ElementDisabled`], or `None` for any other error.
pub(crate) fn element_disabled_error(
    pid: i32,
    window_id: u32,
    error: &anyhow::Error,
    foreground: bool,
) -> Option<cua_driver_core::protocol::ToolResult> {
    let disabled = error.downcast_ref::<crate::input::ax_actions::ElementDisabled>()?;
    Some(element_disabled_result(
        pid, window_id, disabled, foreground,
    ))
}

/// The `target_focus_unconfirmed` refusal for a dispatch error that is a
/// [`crate::input::ax_actions::KeyFocusUnconfirmed`], or `None` for any other
/// error.
pub(crate) fn key_focus_unconfirmed_error(
    error: &anyhow::Error,
) -> Option<cua_driver_core::protocol::ToolResult> {
    error.downcast_ref::<crate::input::ax_actions::KeyFocusUnconfirmed>()?;
    Some(
        cua_driver_core::protocol::ToolResult::error(error.to_string()).with_structured(
            serde_json::json!({
                "code": "target_focus_unconfirmed", "effect": "refused", "dispatched": false,
                "message": error.to_string(),
            }),
        ),
    )
}

fn disabled_refusal(
    pid: i32,
    window_id: u32,
    disabled: &crate::input::ax_actions::ElementDisabled,
    suggest_foreground: bool,
) -> cua_driver_core::protocol::ToolResult {
    let mut text = disabled.to_string();
    let mut structured = serde_json::json!({
        "code": crate::input::ax_actions::ElementDisabled::CODE,
        "effect": "refused",
        "pid": pid,
        "window_id": window_id,
        "action": disabled.action,
    });
    if suggest_foreground {
        let reason = "the app is in the background, which disables some controls";
        text.push_str(&format!(
            ". If {reason}, retry with delivery_mode:\"foreground\""
        ));
        structured["escalation"] =
            serde_json::json!({ "recommended": "foreground", "reason": reason });
    }
    cua_driver_core::protocol::ToolResult::error(text).with_structured(structured)
}

/// Chromium and Electron renderers often discard a background PID-routed key
/// event without any sign. No oracle tells that drop apart from a key that
/// landed, so an unverifiable background key result for such an app names the
/// foreground rung instead of leaving the caller to find the miss on screen.
pub(super) const CHROMIUM_BACKGROUND_KEY_NOTE: &str =
    "Chromium and Electron apps often drop background key events, so this one may not \
     have arrived. If the window shows no change, retry with delivery_mode:\"foreground\" \
     and window_id.";

/// The `escalation` for an unverifiable key result: present only for a
/// background post to a Chromium or Electron app, in the same shape as the
/// Screen Sharing refusals.
pub(super) fn chromium_background_key_escalation(
    foreground: bool,
    chromium_embedder: bool,
) -> Option<serde_json::Value> {
    (!foreground && chromium_embedder).then(|| {
        serde_json::json!({
            "recommended": "foreground",
            "reason": CHROMIUM_BACKGROUND_KEY_NOTE,
            "requires": ["window_id"]
        })
    })
}

/// Re-read `AXEnabled` on a token target and refuse a disabled one before any
/// cursor or input work. The snapshot's `enabled` can be stale. A foreground
/// call into an app that is not frontmost skips the read: activation can
/// enable the control, so a read before activation would refuse a live target.
/// Such a caller must read it again after activation, immediately before input.
pub(crate) async fn refuse_if_disabled(
    pid: i32,
    window_id: u32,
    element: &crate::ax::snapshot::RetainedElement,
    action: &'static str,
    foreground: bool,
) -> Option<cua_driver_core::protocol::ToolResult> {
    if foreground && crate::apps::frontmost_pid() != Some(pid) {
        return None;
    }
    let element = element.clone();
    let checked = tokio::task::spawn_blocking(move || {
        crate::input::ax_actions::ensure_ax_action_enabled(element.as_ptr(), action)
    })
    .await
    .ok()?;
    let error = checked.err()?;
    let disabled = error.downcast_ref::<crate::input::ax_actions::ElementDisabled>()?;
    Some(element_disabled_result(
        pid, window_id, disabled, foreground,
    ))
}

/// Hint shown with every `windowserver_connection_invalid` refusal.
pub(crate) const WINDOWSERVER_INVALID_HINT: &str = "This daemon runs without its own app-bundle identity (a bare `cua-driver serve`), so macOS gives it no valid WindowServer connection and every no-raise focus step fails. Run the app-bundle daemon: `cua-driver permissions grant`.";

/// Structured refusal for a background action whose no-raise focus step got
/// `SLPSPostEventRecordTo` status 1002 (invalid connection). Nothing was sent
/// to the target.
pub(crate) fn windowserver_connection_refusal(
    pid: i32,
    window_id: Option<u32>,
) -> cua_driver_core::protocol::ToolResult {
    cua_driver_core::delivery::background_unavailable_result(
        format!(
            "Background input is not available for pid {pid}: the WindowServer connection is \
             invalid (SLPSPostEventRecordTo returned 1002). {WINDOWSERVER_INVALID_HINT}"
        ),
        "background_unavailable",
        "the daemon has no valid WindowServer connection, so no-raise focus cannot work; \
         run the app-bundle daemon, or retry with delivery_mode:\"foreground\".",
        serde_json::json!({
            "reason": "windowserver_connection_invalid",
            "status": crate::input::skylight::WINDOWSERVER_INVALID_CONNECTION,
            "effect": "refused",
            "pid": pid,
            "window_id": window_id,
            "hint": WINDOWSERVER_INVALID_HINT,
        }),
    )
}

/// The window a pid-only call means: the app's focused window, else its
/// frontmost on-screen window.
pub(crate) fn default_window_for_pid(pid: i32) -> Option<u32> {
    let focused = crate::ax::bindings::focused_window_id_of_pid(pid).map(|window| window.root);
    focused.or_else(|| default_window_for_pid_in(&crate::windows::on_screen_descriptions(), pid))
}

fn default_window_for_pid_in(
    windows: &[crate::windows::WindowDescription],
    pid: i32,
) -> Option<u32> {
    windows
        .iter()
        .find(|window| {
            window.pid == pid
                && window.is_on_screen
                && window.layer == 0
                && window.bounds.width >= 2.0
                && window.bounds.height >= 2.0
        })
        .map(|window| window.window_id)
}

/// The caller holds the desktop lane and retains any addressed element.
/// Outcome of an admitted background exact-target gate.
/// Cooperative wall-clock budget for one exact-target background gate.
pub(crate) const GATE_COOPERATIVE_BUDGET: std::time::Duration =
    cua_driver_core::background_retry::RetryPolicy::DEFAULT.unresponsive_budget;
const GATE_HARD_GRACE: std::time::Duration = std::time::Duration::from_millis(500);
/// Hard async ceiling over the cooperative budget (gives cooperative AX/lock
/// timeouts first shot while bounding any stalled native IPC).
pub(crate) const GATE_HARD_DEADLINE: std::time::Duration =
    GATE_COOPERATIVE_BUDGET.saturating_add(GATE_HARD_GRACE);
pub(crate) const WINDOWSERVER_BUSY: &str = "windowserver_busy";
const GATE_FLIGHTS_MAX_IDLE: usize = 8;

/// Log-only timing and stop telemetry collected from a background gate call.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GateTelemetry {
    pub(crate) gathers: u32,
    pub(crate) ax_ms: Option<u64>,
    pub(crate) lock_ms: Option<u64>,
    pub(crate) stop: Option<&'static str>,
}

/// Outcome of an admitted background exact-target gate.
pub(crate) struct BackgroundGateOutcome {
    pub(crate) under_lock: bool,
    /// True when the gate retried at least once (i.e. paused between gathers).
    pub(crate) retried: bool,
    /// Total gathers performed, including the initial attempt.
    pub(crate) gathers: u32,
    /// The target `WindowDescription` observed by the final gather attempt.
    pub(crate) window: Option<crate::windows::WindowDescription>,
    /// The target app's `AXFocusedWindow` observed by the final gather attempt.
    pub(crate) focused_window: Option<crate::ax::exact_target::AxWindowId>,
    /// `DesktopState::epoch` recorded immediately before the final gather attempt.
    pub(crate) gate_epoch: u64,
    /// `DesktopState::windows_epoch` recorded immediately before the final gather attempt.
    pub(crate) gate_windows_epoch: u64,
    /// Final `BackgroundTargetFacts` gathered for the admitted decision.
    pub(crate) facts: cua_driver_core::background_input::BackgroundTargetFacts,
    /// Total AX sub-phase duration across gathers (ms, log-only).
    pub(crate) ax_ms: u64,
    /// Total screen-lock probe duration across gathers (ms, log-only).
    pub(crate) lock_ms: u64,
    /// Optional stop label if an earlier cooperative stop occurred (log-only).
    pub(crate) stop: Option<&'static str>,
}

/// A refused background gate, with the facts that decided it.
pub(crate) struct BackgroundGateRefusal {
    target: cua_driver_core::background_input::ExactWindowTarget,
    pub(crate) refusal: cua_driver_core::background_input::BackgroundRefusal,
    pub(crate) facts: cua_driver_core::background_input::BackgroundTargetFacts,
    /// Total gathers performed, including the initial attempt.
    pub(crate) gathers: u32,
    /// Total AX sub-phase duration across gathers (ms, log-only).
    pub(crate) ax_ms: u64,
    /// Total screen-lock probe duration across gathers (ms, log-only).
    pub(crate) lock_ms: u64,
    /// Optional stop label describing the refusal (log-only).
    pub(crate) stop: Option<&'static str>,
}

/// AX-side background facts gathered concurrently with `px_frame` resolution
/// (see `tools::click::Native::aim_at_pixel`) so attempt 1 does not repeat AX
/// IPCs or pay a second `spawn_blocking` hop when already admitted.
pub(crate) struct PreGatheredAx {
    pub(crate) ax: crate::ax::exact_target::AxBackgroundFacts,
    pub(crate) focused_window: Option<crate::ax::exact_target::AxWindowId>,
    pub(crate) count_competing_keyboard: bool,
    pub(crate) connected: bool,
    pub(crate) epoch: u64,
    pub(crate) windows_epoch: u64,
    pub(crate) started: std::time::Instant,
    pub(crate) ipc_stop: Option<crate::ax::responsiveness::AxIpcStop>,
    pub(crate) lock_probe_timed_out: bool,
    pub(crate) ax_ms: u64,
    pub(crate) lock_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GateRunError {
    Busy { phase: u8, saw_unresponsive: bool },
    TimedOut { phase: u8, saw_unresponsive: bool },
    Panicked,
}

struct PidGateSlot {
    flight: Arc<cua_driver_core::single_flight::SingleFlight>,
    phase: Arc<std::sync::atomic::AtomicU8>,
    saw_unresponsive: Arc<std::sync::atomic::AtomicBool>,
    /// Set to `true` only when the current holder's hard deadline fires (never
    /// when a caller drops/aborts its own future while draining). Replaced on
    /// every successful acquire so a late timeout from a finished worker cannot
    /// mark a subsequent worker stalled.
    stalled: Arc<std::sync::atomic::AtomicBool>,
    /// Optional wall-clock hard deadline of the current holder so an aborted
    /// worker that remains wedged past its full hard budget also causes later
    /// callers to fail fast.
    hard_deadline: Option<std::time::Instant>,
    /// Signaled immediately after the holder drops its `SingleFlightPermit`
    /// (including on unwind) and when `stalled` flips to `true`.
    released: Arc<tokio::sync::Notify>,
    last_used: u64,
}

struct AcquiredGate {
    permit: cua_driver_core::single_flight::SingleFlightPermit,
    phase: Arc<std::sync::atomic::AtomicU8>,
    saw_unresponsive: Arc<std::sync::atomic::AtomicBool>,
    stalled: Arc<std::sync::atomic::AtomicBool>,
    released: Arc<tokio::sync::Notify>,
}

struct BusyGate {
    phase: u8,
    saw_unresponsive: bool,
    stalled: bool,
    released: Arc<tokio::sync::Notify>,
}

struct NotifyOnDrop(Arc<tokio::sync::Notify>);

impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        self.0.notify_waiters();
    }
}

#[derive(Default)]
struct GateFlightsInner {
    slots: std::collections::HashMap<i32, PidGateSlot>,
    seq: u64,
}

pub(super) struct GateFlights {
    inner: std::sync::Mutex<GateFlightsInner>,
}

impl GateFlights {
    pub(super) fn new() -> Self {
        Self {
            inner: std::sync::Mutex::new(GateFlightsInner::default()),
        }
    }

    fn acquire(
        &self,
        pid: i32,
        cancel_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
        hard_deadline: Option<std::time::Instant>,
    ) -> Result<AcquiredGate, BusyGate> {
        use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.slots.contains_key(&pid) {
            while inner.slots.len() >= GATE_FLIGHTS_MAX_IDLE {
                let Some(evict_pid) = inner
                    .slots
                    .iter()
                    .filter(|(_, slot)| !slot.flight.is_in_flight())
                    .min_by_key(|(_, slot)| slot.last_used)
                    .map(|(&p, _)| p)
                else {
                    break;
                };
                inner.slots.remove(&evict_pid);
            }
        }
        inner.seq = inner.seq.wrapping_add(1);
        let seq = inner.seq;
        let slot = inner.slots.entry(pid).or_insert_with(|| PidGateSlot {
            flight: Arc::new(cua_driver_core::single_flight::SingleFlight::new(
                std::time::Duration::ZERO,
            )),
            phase: Arc::new(AtomicU8::new(crate::ax::exact_target::GATE_PHASE_INIT)),
            saw_unresponsive: Arc::new(AtomicBool::new(false)),
            stalled: Arc::new(AtomicBool::new(false)),
            hard_deadline: None,
            released: Arc::new(tokio::sync::Notify::new()),
            last_used: seq,
        });
        slot.last_used = seq;
        let acquired = match cancel_flag {
            Some(flag) => slot.flight.try_acquire_for_with_flag(pid as u64, flag),
            None => slot.flight.try_acquire_for(pid as u64),
        };
        match acquired {
            Ok(permit) => {
                let stalled = Arc::new(AtomicBool::new(false));
                slot.phase
                    .store(crate::ax::exact_target::GATE_PHASE_INIT, Ordering::Release);
                slot.saw_unresponsive.store(false, Ordering::Release);
                slot.stalled = Arc::clone(&stalled);
                slot.hard_deadline = hard_deadline;
                Ok(AcquiredGate {
                    permit,
                    phase: Arc::clone(&slot.phase),
                    saw_unresponsive: Arc::clone(&slot.saw_unresponsive),
                    stalled,
                    released: Arc::clone(&slot.released),
                })
            }
            Err(_) => Err(BusyGate {
                phase: slot.phase.load(Ordering::Acquire),
                saw_unresponsive: slot.saw_unresponsive.load(Ordering::Acquire),
                stalled: slot.stalled.load(Ordering::Acquire)
                    || slot
                        .hard_deadline
                        .is_some_and(|d| std::time::Instant::now() >= d),
                released: Arc::clone(&slot.released),
            }),
        }
    }
}

static GATE_FLIGHTS: std::sync::LazyLock<GateFlights> = std::sync::LazyLock::new(GateFlights::new);

struct ExpireOnDrop(Option<cua_driver_core::single_flight::SingleFlightDeadline>);

impl ExpireOnDrop {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ExpireOnDrop {
    fn drop(&mut self) {
        if let Some(deadline) = self.0.take() {
            deadline.expire();
        }
    }
}

async fn run_gate_bounded_with_cancel_on<T, F>(
    flights: &GateFlights,
    pid: i32,
    hard_budget: std::time::Duration,
    external_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    work: F,
) -> Result<T, GateRunError>
where
    T: Send + 'static,
    F: FnOnce(
            Arc<std::sync::atomic::AtomicBool>,
            Arc<std::sync::atomic::AtomicU8>,
            Arc<std::sync::atomic::AtomicBool>,
        ) -> T
        + Send
        + 'static,
{
    use std::sync::atomic::Ordering;
    if external_cancel
        .as_ref()
        .is_some_and(|c| c.load(Ordering::Acquire))
    {
        return Err(GateRunError::TimedOut {
            phase: crate::ax::exact_target::GATE_PHASE_INIT,
            saw_unresponsive: false,
        });
    }
    if hard_budget.is_zero() {
        let acquired = flights
            .acquire(pid, external_cancel, None)
            .map_err(|busy| GateRunError::Busy {
                phase: busy.phase,
                saw_unresponsive: busy.saw_unresponsive,
            })?;
        let released = acquired.released;
        drop(acquired.permit);
        released.notify_waiters();
        return Err(GateRunError::TimedOut {
            phase: crate::ax::exact_target::GATE_PHASE_INIT,
            saw_unresponsive: false,
        });
    }
    let holder_hard_deadline = std::time::Instant::now().checked_add(hard_budget);
    run_gate_bounded_until_with_cancel(
        flights,
        pid,
        tokio::time::sleep(hard_budget),
        external_cancel,
        holder_hard_deadline,
        work,
    )
    .await
}

pub(super) async fn run_gate_bounded_on<T, F>(
    flights: &GateFlights,
    pid: i32,
    hard_budget: std::time::Duration,
    work: F,
) -> Result<T, GateRunError>
where
    T: Send + 'static,
    F: FnOnce(
            Arc<std::sync::atomic::AtomicBool>,
            Arc<std::sync::atomic::AtomicU8>,
            Arc<std::sync::atomic::AtomicBool>,
        ) -> T
        + Send
        + 'static,
{
    run_gate_bounded_with_cancel_on(flights, pid, hard_budget, None, work).await
}

pub(super) async fn run_gate_bounded_cancellable_on<T, F>(
    flights: &GateFlights,
    pid: i32,
    hard_budget: std::time::Duration,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    work: F,
) -> Result<T, GateRunError>
where
    T: Send + 'static,
    F: FnOnce(
            Arc<std::sync::atomic::AtomicBool>,
            Arc<std::sync::atomic::AtomicU8>,
            Arc<std::sync::atomic::AtomicBool>,
        ) -> T
        + Send
        + 'static,
{
    run_gate_bounded_with_cancel_on(flights, pid, hard_budget, Some(cancel), work).await
}

#[cfg(test)]
async fn run_gate_bounded_until<T, D, F>(
    flights: &GateFlights,
    pid: i32,
    deadline_fut: D,
    work: F,
) -> Result<T, GateRunError>
where
    T: Send + 'static,
    D: std::future::Future<Output = ()>,
    F: FnOnce(
            Arc<std::sync::atomic::AtomicBool>,
            Arc<std::sync::atomic::AtomicU8>,
            Arc<std::sync::atomic::AtomicBool>,
        ) -> T
        + Send
        + 'static,
{
    run_gate_bounded_until_with_cancel(flights, pid, deadline_fut, None, None, work).await
}

async fn run_gate_bounded_until_with_cancel<T, D, F>(
    flights: &GateFlights,
    pid: i32,
    deadline_fut: D,
    external_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    holder_hard_deadline: Option<std::time::Instant>,
    work: F,
) -> Result<T, GateRunError>
where
    T: Send + 'static,
    D: std::future::Future<Output = ()>,
    F: FnOnce(
            Arc<std::sync::atomic::AtomicBool>,
            Arc<std::sync::atomic::AtomicU8>,
            Arc<std::sync::atomic::AtomicBool>,
        ) -> T
        + Send
        + 'static,
{
    use std::sync::atomic::Ordering;
    let is_cancelled = || {
        external_cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Acquire))
    };
    tokio::pin!(deadline_fut);
    let acquired = loop {
        if is_cancelled() {
            return Err(GateRunError::TimedOut {
                phase: crate::ax::exact_target::GATE_PHASE_INIT,
                saw_unresponsive: false,
            });
        }
        match flights.acquire(pid, external_cancel.clone(), holder_hard_deadline) {
            Ok(acquired) => break acquired,
            Err(busy) => {
                if busy.stalled {
                    return Err(GateRunError::Busy {
                        phase: busy.phase,
                        saw_unresponsive: busy.saw_unresponsive,
                    });
                }
                let notified = busy.released.notified();
                tokio::pin!(notified);
                // Register before re-checking `acquire` so a permit release
                // between the first attempt and awaiting cannot be missed.
                notified.as_mut().enable();
                if is_cancelled() {
                    return Err(GateRunError::TimedOut {
                        phase: crate::ax::exact_target::GATE_PHASE_INIT,
                        saw_unresponsive: false,
                    });
                }
                match flights.acquire(pid, external_cancel.clone(), holder_hard_deadline) {
                    Ok(acquired) => break acquired,
                    Err(retry_busy) if retry_busy.stalled => {
                        return Err(GateRunError::Busy {
                            phase: retry_busy.phase,
                            saw_unresponsive: retry_busy.saw_unresponsive,
                        });
                    }
                    Err(retry_busy) if !Arc::ptr_eq(&busy.released, &retry_busy.released) => {
                        // The slot was released, evicted, and replaced by a new holder.
                        continue;
                    }
                    Err(_) => {}
                }
                tokio::select! {
                    biased;
                    () = &mut notified => {}
                    () = &mut deadline_fut => {
                        return match flights.acquire(
                            pid,
                            external_cancel.clone(),
                            holder_hard_deadline,
                        ) {
                            Ok(acquired) => {
                                let released = acquired.released;
                                drop(acquired.permit);
                                released.notify_waiters();
                                Err(GateRunError::TimedOut {
                                    phase: crate::ax::exact_target::GATE_PHASE_INIT,
                                    saw_unresponsive: false,
                                })
                            }
                            Err(latest) => Err(GateRunError::Busy {
                                phase: latest.phase,
                                saw_unresponsive: latest.saw_unresponsive,
                            }),
                        };
                    }
                }
            }
        }
    };
    let AcquiredGate {
        permit,
        phase,
        saw_unresponsive,
        stalled,
        released,
    } = acquired;
    let cancel = permit.timeout_flag();
    if cancel.load(Ordering::Acquire) {
        drop(permit);
        released.notify_waiters();
        return Err(GateRunError::TimedOut {
            phase: crate::ax::exact_target::GATE_PHASE_INIT,
            saw_unresponsive: false,
        });
    }
    let mut expire = ExpireOnDrop(Some(permit.deadline()));
    let (tx, rx) = tokio::sync::oneshot::channel();
    let worker_phase = Arc::clone(&phase);
    let worker_unresponsive = Arc::clone(&saw_unresponsive);
    let worker_released = Arc::clone(&released);
    tokio::task::spawn_blocking(move || {
        // Declare `tx` and `notify_release` before `permit` so reverse drop
        // order releases the `SingleFlight` slot before waking `Notify` waiters
        // or the receiver on both normal return and panic unwind.
        let tx = tx;
        let notify_release = NotifyOnDrop(worker_released);
        let permit = permit;
        let out = work(cancel, worker_phase, worker_unresponsive);
        drop(permit);
        drop(notify_release);
        let _ = tx.send(out);
    });
    tokio::select! {
        biased;
        res = rx => {
            expire.disarm();
            match res {
                Ok(value) => Ok(value),
                Err(_) => Err(GateRunError::Panicked),
            }
        }
        () = &mut deadline_fut => {
            stalled.store(true, Ordering::Release);
            drop(expire);
            released.notify_waiters();
            Err(GateRunError::TimedOut {
                phase: phase.load(Ordering::Acquire),
                saw_unresponsive: saw_unresponsive.load(Ordering::Acquire),
            })
        }
    }
}

/// Run a blocking background-gate worker under the per-PID [`SingleFlight`]
/// gate with a cancel-safe `hard_budget` ceiling. Dropping the returned future
/// mid-await sets the worker's cancel flag without marking the slot stalled so
/// an immediate caller can wait up to its own deadline while the worker drains;
/// only a genuinely timed-out (stalled) slot causes later callers to fail fast.
pub(crate) async fn run_gate_bounded<T, F>(
    pid: i32,
    hard_budget: std::time::Duration,
    work: F,
) -> Result<T, GateRunError>
where
    T: Send + 'static,
    F: FnOnce(
            Arc<std::sync::atomic::AtomicBool>,
            Arc<std::sync::atomic::AtomicU8>,
            Arc<std::sync::atomic::AtomicBool>,
        ) -> T
        + Send
        + 'static,
{
    run_gate_bounded_on(&GATE_FLIGHTS, pid, hard_budget, work).await
}

/// Like [`run_gate_bounded`], sharing a caller-owned `cancel` flag so dropping
/// a speculative pre-gather handle can signal the worker synchronously before
/// Tokio polls the aborted task.
pub(super) async fn run_gate_bounded_cancellable<T, F>(
    pid: i32,
    hard_budget: std::time::Duration,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    work: F,
) -> Result<T, GateRunError>
where
    T: Send + 'static,
    F: FnOnce(
            Arc<std::sync::atomic::AtomicBool>,
            Arc<std::sync::atomic::AtomicU8>,
            Arc<std::sync::atomic::AtomicBool>,
        ) -> T
        + Send
        + 'static,
{
    run_gate_bounded_cancellable_on(&GATE_FLIGHTS, pid, hard_budget, cancel, work).await
}

pub(crate) fn gate_run_error_stop(err: GateRunError) -> &'static str {
    use crate::ax::exact_target::{GATE_PHASE_AX, GATE_PHASE_SESSION_LOCK};
    match err {
        GateRunError::Busy { .. } => "slot_busy",
        GateRunError::TimedOut {
            phase,
            saw_unresponsive,
        } => {
            if saw_unresponsive || phase == GATE_PHASE_AX {
                "hard_timeout_ax"
            } else if phase == GATE_PHASE_SESSION_LOCK {
                "hard_timeout_lock"
            } else {
                "hard_timeout_ws"
            }
        }
        GateRunError::Panicked => "hard_timeout_ws",
    }
}

fn windowserver_busy_refusal(
    pid: i32,
    window_id: u32,
    reason: &str,
) -> cua_driver_core::protocol::ToolResult {
    cua_driver_core::protocol::ToolResult::error(format!(
        "Background input refused ({WINDOWSERVER_BUSY}): {reason}"
    ))
    .with_structured(serde_json::json!({
        "code": WINDOWSERVER_BUSY,
        "effect": "refused",
        "retryable": true,
        "pid": pid,
        "window_id": window_id,
        "reason": reason,
    }))
}

pub(crate) fn gate_run_error_to_refusal(
    pid: i32,
    window_id: u32,
    err: GateRunError,
) -> cua_driver_core::protocol::ToolResult {
    use crate::ax::exact_target::{GATE_PHASE_AX, GATE_PHASE_SESSION_LOCK};
    use cua_driver_core::background_input::{refusal_codes, BackgroundRefusal};
    match err {
        GateRunError::Busy {
            phase,
            saw_unresponsive,
        } if saw_unresponsive || phase == GATE_PHASE_AX => background_refusal_result(
            pid,
            window_id,
            &BackgroundRefusal {
                code: refusal_codes::APP_UNRESPONSIVE,
                reason: format!(
                    "an earlier accessibility check for pid {pid} is still stalled; refusing fail-closed without sending input"
                ),
                advice: None,
            },
        ),
        GateRunError::TimedOut {
            phase,
            saw_unresponsive,
        } if saw_unresponsive || phase == GATE_PHASE_AX => background_refusal_result(
            pid,
            window_id,
            &BackgroundRefusal {
                code: refusal_codes::APP_UNRESPONSIVE,
                reason: format!(
                    "accessibility check for pid {pid} window {window_id} exceeded the {:.1} s background gate deadline; refusing fail-closed without sending input",
                    GATE_HARD_DEADLINE.as_secs_f64()
                ),
                advice: None,
            },
        ),
        GateRunError::Busy { phase, .. } => {
            let detail = if phase == GATE_PHASE_SESSION_LOCK {
                "an earlier session lock-state check is still stalled"
            } else {
                "an earlier WindowServer/gate check is still in flight"
            };
            windowserver_busy_refusal(
                pid,
                window_id,
                &format!("{detail} for pid {pid}; refusing fail-closed without sending input"),
            )
        }
        GateRunError::TimedOut { phase, .. } => {
            let detail = if phase == GATE_PHASE_SESSION_LOCK {
                "session lock-state probe"
            } else {
                "WindowServer lookup"
            };
            windowserver_busy_refusal(
                pid,
                window_id,
                &format!(
                    "{detail} for pid {pid} window {window_id} exceeded the {:.1} s background gate deadline; refusing fail-closed without sending input",
                    GATE_HARD_DEADLINE.as_secs_f64()
                ),
            )
        }
        GateRunError::Panicked => windowserver_busy_refusal(
            pid,
            window_id,
            &format!(
                "background gate worker for pid {pid} window {window_id} exited unexpectedly; refusing fail-closed without sending input"
            ),
        ),
    }
}

fn gate_retry_budget() -> std::time::Duration {
    let policy = cua_driver_core::background_retry::RetryPolicy::DEFAULT;
    policy.unresponsive_budget.max(policy.unproven_budget)
}

fn empty_fail_closed_facts(
    has_element: bool,
) -> cua_driver_core::background_input::BackgroundTargetFacts {
    use cua_driver_core::background_input::{
        BackgroundTargetFacts, ElementAncestry, WindowServerOwnership,
    };
    BackgroundTargetFacts {
        window_server: WindowServerOwnership::NotFound,
        ax_window_present: false,
        target_minimized: None,
        app_hidden: None,
        competing_keyboard_destinations: 0,
        element: if has_element {
            ElementAncestry::Unproven
        } else {
            ElementAncestry::NotAddressed
        },
        screen_locked: false,
        locked_on_screen_siblings: None,
        app_unresponsive: false,
    }
}

fn action_counts_competing_keyboard(
    action: cua_driver_core::background_input::BackgroundAction,
) -> bool {
    use cua_driver_core::background_input::BackgroundAction;
    matches!(
        action,
        BackgroundAction::InsertText | BackgroundAction::GenericKey
    )
}

impl From<BackgroundGateRefusal> for cua_driver_core::protocol::ToolResult {
    fn from(refused: BackgroundGateRefusal) -> Self {
        let target = refused.target;
        if refused.refusal.code == WINDOWSERVER_BUSY {
            return windowserver_busy_refusal(
                target.pid,
                target.window_id,
                &refused.refusal.reason,
            );
        }
        background_refusal_result(target.pid, target.window_id, &refused.refusal)
    }
}

/// Gathers fresh exact-target facts and asks the pure core for one background
/// decision. `initial_window` is a description the caller just fetched, reused
/// on the first gather attempt.
fn decide_background_window(
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
    action: cua_driver_core::background_input::BackgroundAction,
    locked_input: bool,
    initial_window: Option<crate::windows::WindowDescription>,
) -> Result<BackgroundGateOutcome, BackgroundGateRefusal> {
    decide_background_window_with_ax(
        pid,
        window_id,
        element_ptr,
        action,
        locked_input,
        initial_window,
        None,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn decide_background_window_with_ax(
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
    action: cua_driver_core::background_input::BackgroundAction,
    locked_input: bool,
    initial_window: Option<crate::windows::WindowDescription>,
    initial_ax: Option<PreGatheredAx>,
    allow_cached_window: bool,
) -> Result<BackgroundGateOutcome, BackgroundGateRefusal> {
    decide_background_window_with_bounds(
        pid,
        window_id,
        element_ptr,
        action,
        locked_input,
        initial_window,
        initial_ax,
        allow_cached_window,
        None,
        None,
        None,
        None,
    )
}

fn lock_probe_timeout_refusal() -> cua_driver_core::background_input::BackgroundRefusal {
    cua_driver_core::background_input::BackgroundRefusal {
        code: WINDOWSERVER_BUSY,
        reason: "could not verify screen lock state within the background gate budget; refusing fail-closed without sending input"
            .to_owned(),
        advice: None,
    }
}

fn ax_timeout_refusal(
    pid: i32,
    window_id: u32,
) -> cua_driver_core::background_input::BackgroundRefusal {
    cua_driver_core::background_input::BackgroundRefusal {
        code: cua_driver_core::background_input::refusal_codes::APP_UNRESPONSIVE,
        reason: format!(
            "accessibility check for pid {pid} window {window_id} timed out within the background gate budget; refusing fail-closed without sending input"
        ),
        advice: None,
    }
}

fn gate_stop_label(
    facts: &cua_driver_core::background_input::BackgroundTargetFacts,
    lock_probe_timed_out: bool,
    ipc_stop: Option<crate::ax::responsiveness::AxIpcStop>,
) -> Option<&'static str> {
    if lock_probe_timed_out && !facts.app_unresponsive && !facts.screen_locked {
        Some("hard_timeout_lock")
    } else if ipc_stop == Some(crate::ax::responsiveness::AxIpcStop::Timeout)
        && !facts.app_unresponsive
        && !facts.screen_locked
    {
        Some("ax_timeout")
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn decide_bounded_background_facts(
    target: cua_driver_core::background_input::ExactWindowTarget,
    facts: &cua_driver_core::background_input::BackgroundTargetFacts,
    action: cua_driver_core::background_input::BackgroundAction,
    locked_input: bool,
    lock_probe_timed_out: bool,
    ipc_timed_out: bool,
    cancelled: bool,
    check_menu_open: impl FnOnce() -> bool,
) -> cua_driver_core::background_input::BackgroundInputDecision {
    use cua_driver_core::background_input::{
        decide_background_input_under_lock, BackgroundInputDecision, ElementAncestry,
    };
    if lock_probe_timed_out && !facts.app_unresponsive && !facts.screen_locked {
        return BackgroundInputDecision::Refuse(lock_probe_timeout_refusal());
    }
    if cancelled {
        return BackgroundInputDecision::Refuse(lock_probe_timeout_refusal());
    }
    if locked_input && facts.screen_locked {
        return decide_background_input_under_lock(target, facts, action);
    }
    if facts.screen_locked {
        // Keep `screen_locked` ahead of cooperative `ax_timeout` whenever the
        // lock probe confirmed `Some(true)`, and skip menu-window reads.
        return decide_with_open_menu(target, facts, action, false);
    }
    if ipc_timed_out && !facts.app_unresponsive {
        // Cooperative deadline timeout during AX gathering cleared `records`
        // without proving the window off-Space; refuse fail-closed with no
        // escalation advice and skip unbounded menu-window reads.
        return BackgroundInputDecision::Refuse(ax_timeout_refusal(target.pid, target.window_id));
    }
    // An unproven item of a Catalyst-style menu: is a menu of the app still on
    // screen (so a refusal does not leave it open silently)?
    // A blocked app answers none of these reads; each would wait out the
    // messaging timeout, so skip them while it is blocked.
    let menu_open =
        facts.element == ElementAncestry::Unproven && !facts.app_unresponsive && check_menu_open();
    decide_with_open_menu(target, facts, action, menu_open)
}

#[allow(clippy::too_many_arguments)]
fn decide_background_window_with_bounds(
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
    action: cua_driver_core::background_input::BackgroundAction,
    locked_input: bool,
    initial_window: Option<crate::windows::WindowDescription>,
    initial_ax: Option<PreGatheredAx>,
    allow_cached_window: bool,
    budget_anchor: Option<std::time::Instant>,
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    phase: Option<Arc<std::sync::atomic::AtomicU8>>,
    saw_unresponsive: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> Result<BackgroundGateOutcome, BackgroundGateRefusal> {
    use cua_driver_core::background_input::{BackgroundInputDecision, ExactWindowTarget};
    use std::sync::atomic::{AtomicBool, Ordering};
    // The pacing work waits out the settle time of a click that was posted
    // just before this gate, before it gathers the target facts.
    crate::input::order::FAST_CLICK.settle();
    let target = ExactWindowTarget { pid, window_id };
    let lock_timed_out = Arc::new(AtomicBool::new(false));
    let ipc_timed_out = Arc::new(AtomicBool::new(false));
    let cancel_for_decide = cancel.clone();
    let lock_for_decide = Arc::clone(&lock_timed_out);
    let ipc_for_decide = Arc::clone(&ipc_timed_out);
    let mut source = LiveFactSource::for_action(pid, window_id, element_ptr, action, locked_input)
        .with_initial_window(initial_window)
        .with_initial_ax(initial_ax)
        .with_allow_cached_window(allow_cached_window)
        .with_bounds(
            cancel,
            phase,
            saw_unresponsive,
            Some(lock_timed_out),
            Some(ipc_timed_out),
        );
    if let Some(anchor) = budget_anchor {
        let started = source.started.min(anchor);
        source = source.with_started(started);
    }
    let (facts, decision, report) = cua_driver_core::background_retry::decide_with_retry(
        &mut source,
        cua_driver_core::background_retry::RetryPolicy::DEFAULT,
        |facts| {
            decide_bounded_background_facts(
                target,
                facts,
                action,
                locked_input,
                lock_for_decide.load(Ordering::Acquire),
                ipc_for_decide.load(Ordering::Acquire),
                cancel_for_decide
                    .as_ref()
                    .is_some_and(|c| c.load(Ordering::Acquire)),
                || {
                    element_ptr.is_some_and(|ptr| unsafe {
                        crate::ax::exact_target::in_parentless_menu(
                            ptr as crate::ax::bindings::AXUIElementRef,
                        )
                    }) && crate::windows::menu_window_ids(pid).is_some_and(|ids| !ids.is_empty())
                },
            )
        },
    );
    let under_lock = locked_input && facts.screen_locked;
    let stop = gate_stop_label(
        &facts,
        source.last_lock_probe_timed_out,
        source.last_ipc_stop,
    );
    match decision {
        BackgroundInputDecision::Execute { .. } => Ok(BackgroundGateOutcome {
            under_lock,
            retried: report.gathers > 1,
            gathers: report.gathers,
            window: source.last_window.take(),
            focused_window: source.last_focused_window.take(),
            gate_epoch: source.last_epoch,
            gate_windows_epoch: source.last_windows_epoch,
            facts,
            ax_ms: source.total_ax_ms,
            lock_ms: source.total_lock_ms,
            stop,
        }),
        BackgroundInputDecision::Refuse(refusal) => Err(BackgroundGateRefusal {
            target,
            refusal,
            facts,
            gathers: report.gathers,
            ax_ms: source.total_ax_ms,
            lock_ms: source.total_lock_ms,
            stop,
        }),
    }
}

#[derive(Clone, Copy)]
struct RetryWindowSnapshot {
    connected: bool,
    epoch: u64,
    windows_epoch: u64,
}

/// Choose whether `LiveFactSource::gather` may reuse a prior
/// `WindowDescription` instead of calling `describe_window`. On retries, reuse
/// is allowed only while the desktop observer remained connected across both
/// attempts, both `epoch` (which advances on `Event::Configure` for
/// `AXMoved`/`AXResized`) and `windows_epoch` are unchanged, and the prior
/// gather observed `WindowServerOwnership::SamePid`.
fn reusable_retry_window(
    initial_window: Option<crate::windows::WindowDescription>,
    prior_window: Option<&crate::windows::WindowDescription>,
    prior_same_pid: bool,
    prior: RetryWindowSnapshot,
    current: RetryWindowSnapshot,
) -> Option<crate::windows::WindowDescription> {
    if let Some(window) = initial_window {
        return Some(window);
    }
    if current.connected
        && prior.connected
        && prior_same_pid
        && prior.epoch == current.epoch
        && prior.windows_epoch == current.windows_epoch
    {
        return prior_window.cloned();
    }
    None
}

#[cfg(test)]
mod retry_window_tests {
    use super::{action_counts_competing_keyboard, reusable_retry_window, RetryWindowSnapshot};
    use crate::windows::{WindowBounds, WindowDescription};
    use cua_driver_core::background_input::BackgroundAction;

    fn desc(window_id: u32, pid: i32) -> WindowDescription {
        WindowDescription {
            window_id,
            pid,
            app_name: "App".into(),
            title: "Main".into(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            layer: 0,
            is_on_screen: true,
            alpha: 1.0,
        }
    }

    fn snap(connected: bool, epoch: u64, windows_epoch: u64) -> RetryWindowSnapshot {
        RetryWindowSnapshot {
            connected,
            epoch,
            windows_epoch,
        }
    }

    #[test]
    fn retry_reuses_prior_window_only_when_connected_same_pid_and_epoch_unchanged() {
        let prior = desc(10, 42);
        let initial = desc(10, 42);
        assert!(reusable_retry_window(
            Some(initial),
            None,
            false,
            snap(false, 0, 0),
            snap(false, 1, 9)
        )
        .is_some());
        assert!(reusable_retry_window(
            None,
            Some(&prior),
            true,
            snap(true, 3, 5),
            snap(true, 3, 5)
        )
        .is_some());
        assert!(reusable_retry_window(
            None,
            Some(&prior),
            false,
            snap(true, 3, 5),
            snap(true, 3, 5)
        )
        .is_none());
        assert!(reusable_retry_window(
            None,
            Some(&prior),
            true,
            snap(false, 3, 5),
            snap(true, 3, 5)
        )
        .is_none());
        assert!(reusable_retry_window(
            None,
            Some(&prior),
            true,
            snap(true, 3, 5),
            snap(false, 3, 5)
        )
        .is_none());
        assert!(reusable_retry_window(
            None,
            Some(&prior),
            true,
            snap(true, 3, 5),
            snap(true, 4, 5)
        )
        .is_none());
        assert!(reusable_retry_window(
            None,
            Some(&prior),
            true,
            snap(true, 3, 5),
            snap(true, 3, 6)
        )
        .is_none());
    }

    #[test]
    fn competing_keyboard_flag_matches_keyboard_actions() {
        assert!(action_counts_competing_keyboard(
            BackgroundAction::InsertText
        ));
        assert!(action_counts_competing_keyboard(
            BackgroundAction::GenericKey
        ));
        assert!(!action_counts_competing_keyboard(
            BackgroundAction::WindowPointer
        ));
    }
}

/// Live fact source for the shared bounded retry
/// ([`cua_driver_core::background_retry`]): gathers from the real window
/// server and accessibility tree, and waits on the real clock. Blocking; call
/// it from a blocking context with the addressed element (if any) retained.
pub(crate) struct LiveFactSource {
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
    count_competing_keyboard: bool,
    count_locked_siblings: bool,
    started: std::time::Instant,
    deadline: std::time::Instant,
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    phase: Option<Arc<std::sync::atomic::AtomicU8>>,
    saw_unresponsive: Option<Arc<std::sync::atomic::AtomicBool>>,
    lock_timed_out_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
    ipc_timed_out_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Optional `WindowDescription` reused on the first gather attempt.
    initial_window: Option<crate::windows::WindowDescription>,
    /// Optional AX-side facts gathered concurrently for the first attempt.
    initial_ax: Option<PreGatheredAx>,
    /// Allow the first attempt to reuse a fresh observer-backed
    /// `WindowDescriptionCache` entry once live `AXWindows` confirms ownership.
    allow_cached_window: bool,
    last_window: Option<crate::windows::WindowDescription>,
    last_focused_window: Option<crate::ax::exact_target::AxWindowId>,
    last_window_from_cache: bool,
    last_lock_probe_timed_out: bool,
    last_ipc_stop: Option<crate::ax::responsiveness::AxIpcStop>,
    total_ax_ms: u64,
    total_lock_ms: u64,
    last_epoch: u64,
    last_windows_epoch: u64,
    last_connected: bool,
    last_window_same_pid: bool,
}

impl LiveFactSource {
    pub(crate) fn new(pid: i32, window_id: u32, element_ptr: Option<usize>) -> Self {
        let started = std::time::Instant::now();
        Self {
            pid,
            window_id,
            element_ptr,
            count_competing_keyboard: true,
            count_locked_siblings: true,
            started,
            deadline: started + gate_retry_budget(),
            cancel: None,
            phase: None,
            saw_unresponsive: None,
            lock_timed_out_flag: None,
            ipc_timed_out_flag: None,
            initial_window: None,
            initial_ax: None,
            allow_cached_window: false,
            last_window: None,
            last_focused_window: None,
            last_window_from_cache: false,
            last_lock_probe_timed_out: false,
            last_ipc_stop: None,
            total_ax_ms: 0,
            total_lock_ms: 0,
            last_epoch: 0,
            last_windows_epoch: 0,
            last_connected: false,
            last_window_same_pid: false,
        }
    }

    pub(crate) fn with_initial_window(
        mut self,
        window: Option<crate::windows::WindowDescription>,
    ) -> Self {
        self.initial_window = window;
        self
    }

    fn with_initial_ax(mut self, initial_ax: Option<PreGatheredAx>) -> Self {
        if let Some(ref pre) = initial_ax {
            self.started = pre.started;
            self.deadline = pre.started + gate_retry_budget();
        }
        self.initial_ax = initial_ax;
        self
    }

    fn with_started(mut self, started: std::time::Instant) -> Self {
        self.started = started;
        self.deadline = started + gate_retry_budget();
        self
    }

    fn with_allow_cached_window(mut self, allow: bool) -> Self {
        self.allow_cached_window = allow;
        self
    }

    fn with_bounds(
        mut self,
        cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
        phase: Option<Arc<std::sync::atomic::AtomicU8>>,
        saw_unresponsive: Option<Arc<std::sync::atomic::AtomicBool>>,
        lock_timed_out_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
        ipc_timed_out_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> Self {
        self.cancel = cancel;
        self.phase = phase;
        self.saw_unresponsive = saw_unresponsive;
        self.lock_timed_out_flag = lock_timed_out_flag;
        self.ipc_timed_out_flag = ipc_timed_out_flag;
        self
    }

    fn for_action(
        pid: i32,
        window_id: u32,
        element_ptr: Option<usize>,
        action: cua_driver_core::background_input::BackgroundAction,
        locked_input: bool,
    ) -> Self {
        Self {
            count_competing_keyboard: action_counts_competing_keyboard(action),
            count_locked_siblings: locked_input,
            ..Self::new(pid, window_id, element_ptr)
        }
    }
}

impl cua_driver_core::background_retry::FactSource for LiveFactSource {
    fn gather(&mut self) -> cua_driver_core::background_input::BackgroundTargetFacts {
        use cua_driver_core::background_input::WindowServerOwnership;
        use std::sync::atomic::Ordering;
        self.last_lock_probe_timed_out = false;
        self.last_ipc_stop = None;
        if let Some(ref flag) = self.lock_timed_out_flag {
            flag.store(false, Ordering::Release);
        }
        if let Some(ref flag) = self.ipc_timed_out_flag {
            flag.store(false, Ordering::Release);
        }
        if self
            .cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Acquire))
        {
            return empty_fail_closed_facts(self.element_ptr.is_some());
        }
        if let Some(pre) = self.initial_ax.take() {
            let allow_cached = std::mem::take(&mut self.allow_cached_window);
            let mut window_from_cache = false;
            let window = self
                .initial_window
                .take()
                .filter(|w| w.window_id == self.window_id)
                .inspect(|_| {
                    window_from_cache = allow_cached;
                })
                .or_else(|| {
                    if let Some(ref phase) = self.phase {
                        phase.store(
                            crate::ax::exact_target::GATE_PHASE_WINDOWSERVER,
                            Ordering::Release,
                        );
                    }
                    crate::windows::describe_window(self.window_id)
                });
            let facts = crate::ax::exact_target::assemble_background_facts(
                self.pid,
                window.as_ref(),
                pre.ax,
            );
            self.last_window = window;
            self.last_focused_window = pre.focused_window;
            self.last_window_from_cache = window_from_cache;
            self.last_lock_probe_timed_out = pre.lock_probe_timed_out;
            self.last_ipc_stop = pre.ipc_stop;
            self.total_ax_ms = self.total_ax_ms.saturating_add(pre.ax_ms);
            self.total_lock_ms = self.total_lock_ms.saturating_add(pre.lock_ms);
            if pre.lock_probe_timed_out {
                if let Some(ref flag) = self.lock_timed_out_flag {
                    flag.store(true, Ordering::Release);
                }
            }
            if pre.ipc_stop == Some(crate::ax::responsiveness::AxIpcStop::Timeout) {
                if let Some(ref flag) = self.ipc_timed_out_flag {
                    flag.store(true, Ordering::Release);
                }
            }
            if facts.app_unresponsive {
                if let Some(ref flag) = self.saw_unresponsive {
                    flag.store(true, Ordering::Release);
                }
            }
            self.last_epoch = pre.epoch;
            self.last_windows_epoch = pre.windows_epoch;
            self.last_connected = pre.connected;
            self.last_window_same_pid = facts.window_server == WindowServerOwnership::SamePid;
            return facts;
        }
        if std::mem::take(&mut self.last_window_from_cache) {
            crate::windows::invalidate_window_description(self.window_id);
            self.last_window = None;
            self.last_window_same_pid = false;
        }
        let snap = cua_driver_core::desktop_state::desktop().snapshot();
        let reused_window = reusable_retry_window(
            self.initial_window.take(),
            self.last_window.as_ref(),
            self.last_window_same_pid,
            RetryWindowSnapshot {
                connected: self.last_connected,
                epoch: self.last_epoch,
                windows_epoch: self.last_windows_epoch,
            },
            RetryWindowSnapshot {
                connected: snap.connected,
                epoch: snap.epoch,
                windows_epoch: snap.windows_epoch,
            },
        );
        let allow_cached_window = std::mem::take(&mut self.allow_cached_window);
        let gathered =
            crate::ax::exact_target::gather_background_facts_with_window_and_cache_within(
                self.pid,
                self.window_id,
                self.element_ptr,
                self.count_competing_keyboard,
                self.count_locked_siblings,
                reused_window,
                allow_cached_window,
                Some(self.deadline),
                self.cancel.as_deref(),
                self.phase.as_deref(),
            );
        self.last_window = gathered.window;
        self.last_focused_window = gathered.focused_window;
        self.last_window_from_cache = gathered.window_from_cache;
        self.last_lock_probe_timed_out = gathered.lock_probe_timed_out;
        self.last_ipc_stop = gathered.ipc_stop;
        self.total_ax_ms = self.total_ax_ms.saturating_add(gathered.ax_ms);
        self.total_lock_ms = self.total_lock_ms.saturating_add(gathered.lock_ms);
        if gathered.lock_probe_timed_out {
            if let Some(ref flag) = self.lock_timed_out_flag {
                flag.store(true, Ordering::Release);
            }
        }
        if gathered.ipc_stop == Some(crate::ax::responsiveness::AxIpcStop::Timeout) {
            if let Some(ref flag) = self.ipc_timed_out_flag {
                flag.store(true, Ordering::Release);
            }
        }
        if gathered.facts.app_unresponsive {
            if let Some(ref flag) = self.saw_unresponsive {
                flag.store(true, Ordering::Release);
            }
        }
        self.last_epoch = snap.epoch;
        self.last_windows_epoch = snap.windows_epoch;
        self.last_connected = snap.connected;
        self.last_window_same_pid = gathered.facts.window_server == WindowServerOwnership::SamePid;
        gathered.facts
    }
    fn elapsed(&mut self) -> std::time::Duration {
        self.started.elapsed()
    }
    fn pause(&mut self, duration: std::time::Duration) {
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};
        let end = (Instant::now() + duration).min(self.deadline);
        loop {
            if self
                .cancel
                .as_ref()
                .is_some_and(|c| c.load(Ordering::Acquire))
            {
                return;
            }
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return;
            }
            std::thread::sleep(remaining.min(Duration::from_millis(25)));
        }
    }
}

/// [`decide_background_input`], plus a note when `menu_open` (the addressed
/// item belongs to a menu that names no window, and a menu of the app is on
/// screen): an `element_outside_target_window` refusal then says the menu is
/// still open and recommends the foreground route that picks the item.
/// Admission is unchanged.
///
/// [`decide_background_input`]: cua_driver_core::background_input::decide_background_input
fn decide_with_open_menu(
    target: cua_driver_core::background_input::ExactWindowTarget,
    facts: &cua_driver_core::background_input::BackgroundTargetFacts,
    action: cua_driver_core::background_input::BackgroundAction,
    menu_open: bool,
) -> cua_driver_core::background_input::BackgroundInputDecision {
    use cua_driver_core::background_input::{
        decide_background_input, refusal_codes, BackgroundInputDecision,
    };
    match decide_background_input(target, facts, action) {
        BackgroundInputDecision::Refuse(mut refusal)
            if menu_open && refusal.code == refusal_codes::ELEMENT_OUTSIDE_TARGET_WINDOW =>
        {
            refusal.reason.push_str(
                ". It is an item of a menu that names no window, and a menu of this app is \
                 still on screen; click this item with delivery_mode \"foreground\" to pick it",
            );
            refusal.advice = Some("foreground");
            BackgroundInputDecision::Refuse(refusal)
        }
        decision => decision,
    }
}

/// The keyboard action class for a window-addressed background key or text
/// request. When the focus-record transport exists the exact window is made
/// the app's key window for the duration of the post (see
/// [`post_keys_to_window`]), so a second same-pid window is not ambiguous.
/// Without it the caller's fail-closed `generic` class applies.
pub(crate) fn window_keyboard_action(
    generic: cua_driver_core::background_input::BackgroundAction,
) -> cua_driver_core::background_input::BackgroundAction {
    if crate::input::skylight::is_focus_without_raise_available() {
        cua_driver_core::background_input::BackgroundAction::ExactWindowKeys
    } else {
        generic
    }
}

/// Make `window_id` the app's key window, confirmed, for pid-routed keys.
/// `Ok(None)` when no window is addressed or the SPIs are missing (keys go
/// where they always did). `Err` carries the refusal text: no key may be
/// posted, it could reach a sibling window.
/// Optional epoch-validated intra-request hints passed into
/// [`acquire_key_scope_with_hints`].
#[derive(Default)]
pub(crate) struct KeyScopeHints {
    pub(crate) focused_window: Option<(crate::ax::exact_target::AxWindowId, u64)>,
    pub(crate) focused_element_window: Option<(Option<u32>, crate::windows::FocusedElementStamp)>,
    pub(crate) on_screen: Option<crate::windows::OnScreenWindows>,
}

fn validate_on_screen_hint(
    on_screen: &mut crate::windows::OnScreenWindows,
    connected: bool,
    windows_epoch: u64,
    epoch: u64,
) -> Option<&[crate::windows::WindowDescription]> {
    if connected {
        on_screen.clear_if_stale((windows_epoch, epoch));
        on_screen.as_deref()
    } else {
        on_screen.clear();
        None
    }
}

/// Per-step timings recorded inside [`acquire_key_scope_with_hints`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct KeyScopeTimings {
    pub(crate) toolkit_detect_ms: u64,
    pub(crate) key_scope_enter_ms: u64,
}

fn duration_ms(started: std::time::Instant) -> u64 {
    started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

pub(crate) fn key_scope(
    pid: i32,
    window_id: Option<u32>,
) -> Result<Option<crate::input::skylight::WindowKeyScope>, String> {
    key_scope_with_hints(pid, window_id, KeyScopeHints::default()).map(|(scope, _)| scope)
}

fn key_scope_with_hints(
    pid: i32,
    window_id: Option<u32>,
    hints: KeyScopeHints,
) -> Result<
    (
        Option<crate::input::skylight::WindowKeyScope>,
        KeyScopeTimings,
    ),
    String,
> {
    let mut timings = KeyScopeTimings::default();
    match window_id {
        Some(wid) if crate::input::skylight::is_focus_without_raise_available() => {
            // GTK 3 on Quartz routes keys through the window of the event
            // only while `NSApp` is active, so its app is told it is active
            // (without being raised) before its window is made key.
            let toolkit_started = std::time::Instant::now();
            let toolkit = crate::input::pointer_toolkit::detect(pid);
            timings.toolkit_detect_ms = duration_ms(toolkit_started);
            let enter_started = std::time::Instant::now();
            let activation = (toolkit
                == Some(crate::input::pointer_toolkit::PointerReadingToolkit::GdkQuartz))
            .then(|| crate::input::appkit_activation::hold_active(pid, wid))
            .transpose()?;
            let mut on_screen = hints.on_screen.unwrap_or_default();
            let entry_hints = if activation.is_some() {
                crate::input::skylight::KeyScopeEntryHints::default()
            } else {
                let snap = cua_driver_core::desktop_state::desktop().snapshot();
                let focus_obs = u32::try_from(pid)
                    .ok()
                    .and_then(crate::events::active_focused_element_observer_state);
                let focused_window = hints.focused_window.and_then(|(window, epoch)| {
                    (snap.connected && snap.epoch == epoch).then_some(window)
                });
                let focused_element_window =
                    hints.focused_element_window.and_then(|(ew, stamp)| {
                        stamp
                            .matches(pid, snap.connected, snap.epoch, focus_obs)
                            .then_some(ew)
                    });
                let validated_on_screen = validate_on_screen_hint(
                    &mut on_screen,
                    snap.connected,
                    snap.windows_epoch,
                    snap.epoch,
                );
                crate::input::skylight::KeyScopeEntryHints {
                    focused_window,
                    focused_element_window,
                    on_screen: validated_on_screen,
                    allow_primed_cache: true,
                }
            };
            let mut scope = crate::input::skylight::enter_exact_window_key_with_hints(
                pid as libc::pid_t,
                wid,
                entry_hints,
            )?;
            if let Some(lease) = activation {
                scope.hold_activation(lease);
            }
            crate::input::order::await_field(pid, window_id);
            timings.key_scope_enter_ms = duration_ms(enter_started);
            Ok((Some(scope), timings))
        }
        _ => {
            crate::input::order::await_field(pid, window_id);
            Ok((None, timings))
        }
    }
}

/// [`key_scope`] for an async tool: runs the blocking prime off the runtime and
/// turns an unconfirmed key window into the structured `window_not_key`
/// refusal. Foreground requests and pid-only calls hold no scope.
pub(crate) async fn acquire_key_scope(
    pid: i32,
    window_id: Option<u32>,
    foreground: bool,
) -> Result<Option<crate::input::skylight::WindowKeyScope>, cua_driver_core::protocol::ToolResult> {
    acquire_key_scope_with_hints(pid, window_id, foreground, KeyScopeHints::default())
        .await
        .map(|(scope, _)| scope)
}

/// Like [`acquire_key_scope`], reusing epoch-validated intra-request hints on
/// the initial attempt and returning split `toolkit_detect` / `key_scope_enter`
/// timings.
pub(crate) async fn acquire_key_scope_with_hints(
    pid: i32,
    window_id: Option<u32>,
    foreground: bool,
    hints: KeyScopeHints,
) -> Result<
    (
        Option<crate::input::skylight::WindowKeyScope>,
        KeyScopeTimings,
    ),
    cua_driver_core::protocol::ToolResult,
> {
    let Some(wid) = window_id.filter(|_| !foreground) else {
        let _ =
            tokio::task::spawn_blocking(move || crate::input::order::await_field(pid, window_id))
                .await;
        return Ok((None, KeyScopeTimings::default()));
    };
    match cua_driver_core::desktop_state::spawn_blocking(move || {
        key_scope_or_refusal_with_hints(pid, wid, hints)
    })
    .await
    {
        Ok(scope) => scope,
        Err(error) => Err(cua_driver_core::protocol::ToolResult::error(format!(
            "Could not prepare the key window for pid {pid}: {error}"
        ))),
    }
}

/// Blocking [`acquire_key_scope`] for a background window, for callers that
/// already run off the runtime.
pub(crate) fn key_scope_or_refusal(
    pid: i32,
    wid: u32,
) -> Result<Option<crate::input::skylight::WindowKeyScope>, cua_driver_core::protocol::ToolResult> {
    key_scope_or_refusal_with_hints(pid, wid, KeyScopeHints::default()).map(|(scope, _)| scope)
}

fn key_scope_or_refusal_with_hints(
    pid: i32,
    wid: u32,
    hints: KeyScopeHints,
) -> Result<
    (
        Option<crate::input::skylight::WindowKeyScope>,
        KeyScopeTimings,
    ),
    cua_driver_core::protocol::ToolResult,
> {
    match key_scope_with_hints(pid, Some(wid), hints) {
        Ok(pair) => Ok(pair),
        Err(_) if crate::input::skylight::windowserver_connection_invalid() => {
            Err(windowserver_connection_refusal(pid, Some(wid)))
        }
        Err(reason) => Err(background_refusal_result(
            pid,
            wid,
            &cua_driver_core::background_input::BackgroundRefusal {
                code: WINDOW_NOT_KEY,
                reason,
                advice: Some("foreground"),
            },
        )),
    }
}

/// Refuse a background pointer press at screen point `(x, y)` of `window_id`
/// when a popup or menu of the same app covers that point (issue #4242). The
/// press is routed to `window_id` by number, so it would land on the window
/// under the popup the caller sees. Foreground delivery is not checked: it
/// goes through the HID tap and hits the surface on top.
///
/// Reuses or populates a request-scoped on-screen snapshot so subsequent
/// pre-action checks avoid repeating `CGWindowListCopyWindowInfo`.
pub(crate) async fn refuse_point_under_own_popup_with_windows(
    pid: i32,
    window_id: u32,
    x: f64,
    y: f64,
    mut windows: crate::windows::OnScreenWindows,
) -> Result<crate::windows::OnScreenWindows, cua_driver_core::protocol::ToolResult> {
    let (cover, windows) = tokio::task::spawn_blocking(move || {
        let cover = if let Some(slice) = windows.as_deref() {
            crate::windows::same_app_surface_over_in(slice, pid, window_id, x, y)
        } else {
            match crate::windows::same_app_surface_over_targeted(pid, window_id, x, y) {
                crate::windows::TargetedPopupCheck::Clear => None,
                crate::windows::TargetedPopupCheck::Covered(cover) => Some(cover),
                crate::windows::TargetedPopupCheck::FallbackRequired => {
                    crate::windows::same_app_surface_over_in(
                        windows.get_or_capture(),
                        pid,
                        window_id,
                        x,
                        y,
                    )
                }
            }
        };
        (cover, windows)
    })
    .await
    .unwrap_or_else(|_| (None, crate::windows::OnScreenWindows::default()));
    let Some(cover) = cover else {
        return Ok(windows);
    };
    // The popup's own id may resolve to no AXWindow; name the window whose
    // tree holds its items (#7672).
    let host = crate::ax::popup_host::popup_host_window_bounded(pid, cover.window_id).await;
    Err(own_popup_refusal(pid, window_id, x, y, &cover, host))
}

fn own_popup_refusal(
    pid: i32,
    window_id: u32,
    x: f64,
    y: f64,
    cover: &crate::windows::WindowDescription,
    cover_host_window: Option<u32>,
) -> cua_driver_core::protocol::ToolResult {
    let snapshot_window = cover_host_window.unwrap_or(cover.window_id);
    let hint = format!(
        "A popup or menu of this app (window {}) covers that point, so a background click \
         would land on window {window_id} under it. Click its item by element_token from \
         get_window_state with window_id {snapshot_window}, dismiss it, or use \
         delivery_mode:\"foreground\".",
        cover.window_id
    );
    let mut structured = serde_json::json!({
        "code": "target_occluded",
        "effect": "refused",
        "pid": pid,
        "target_window": window_id,
        "covering_window": cover.window_id,
        "covering_pid": cover.pid,
        "covering_layer": cover.layer,
        "covering_bounds": {
            "x": cover.bounds.x,
            "y": cover.bounds.y,
            "width": cover.bounds.width,
            "height": cover.bounds.height,
        },
        "screen_point": [x, y],
        "hint": hint,
    });
    if let Some(host) = cover_host_window {
        structured["covering_ax_host_window"] = serde_json::json!(host);
    }
    cua_driver_core::protocol::ToolResult::error(format!(
        "Background pointer press refused at screen ({x:.1}, {y:.1}): window {} of pid {pid} \
         is drawn over window {window_id} there. {hint}",
        cover.window_id
    ))
    .with_structured(structured)
}

#[cfg(test)]
mod own_popup_refusal_tests {
    use super::own_popup_refusal;

    fn menu() -> crate::windows::WindowDescription {
        crate::windows::WindowDescription {
            window_id: 501,
            pid: 11,
            app_name: "App".into(),
            title: String::new(),
            bounds: crate::windows::WindowBounds {
                x: 300.,
                y: 200.,
                width: 240.,
                height: 400.,
            },
            layer: 101,
            is_on_screen: true,
            alpha: 1.0,
        }
    }

    fn structured(result: &cua_driver_core::protocol::ToolResult) -> serde_json::Value {
        result
            .structured_content
            .clone()
            .expect("structured refusal")
    }

    /// #7672: the hint names the window whose tree holds the popup's items,
    /// not the popup's own id, which resolves to an empty tree.
    #[test]
    fn the_hint_names_the_window_whose_tree_holds_the_popup() {
        let result = own_popup_refusal(11, 77, 400., 300., &menu(), Some(77));
        let structured = structured(&result);
        assert_eq!(structured["code"], "target_occluded");
        assert_eq!(structured["covering_window"], 501);
        assert_eq!(structured["covering_ax_host_window"], 77);
        let hint = structured["hint"].as_str().expect("hint");
        assert!(
            hint.contains("get_window_state with window_id 77,"),
            "{hint}"
        );
    }

    #[test]
    fn without_a_host_the_hint_names_the_popup() {
        let result = own_popup_refusal(11, 77, 400., 300., &menu(), None);
        let structured = structured(&result);
        assert!(structured.get("covering_ax_host_window").is_none());
        let hint = structured["hint"].as_str().expect("hint");
        assert!(
            hint.contains("get_window_state with window_id 501,"),
            "{hint}"
        );
    }
}

/// Refusal code when the addressed window cannot be confirmed as the app's
/// key window: no key is sent, none could be proven to reach it.
pub(crate) const WINDOW_NOT_KEY: &str = "window_not_key";

/// Gather fresh exact-target facts and ask the pure core for one background
/// decision. The desktop lane the call holds keeps any other action from
/// changing them before it acts.
pub(crate) async fn gate_background_window_action(
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
    action: cua_driver_core::background_input::BackgroundAction,
) -> Result<(), cua_driver_core::protocol::ToolResult> {
    gate_background_window(pid, window_id, element_ptr, action, false, None).await??;
    Ok(())
}

/// [`decide_background_window`] off the async runtime, keeping the element
/// alive. The outer error means the facts could not be gathered.
pub(crate) async fn gate_background_window(
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
    action: cua_driver_core::background_input::BackgroundAction,
    locked_input: bool,
    initial_window: Option<crate::windows::WindowDescription>,
) -> Result<
    Result<BackgroundGateOutcome, BackgroundGateRefusal>,
    cua_driver_core::protocol::ToolResult,
> {
    gate_background_window_inner(
        pid,
        window_id,
        element_ptr,
        action,
        locked_input,
        initial_window,
        None,
        false,
        None,
        None,
    )
    .await
}

fn zero_budget_gate_error(initial_ax: Option<&PreGatheredAx>) -> GateRunError {
    use crate::ax::exact_target::{
        GATE_PHASE_AX, GATE_PHASE_SESSION_LOCK, GATE_PHASE_WINDOWSERVER,
    };
    let saw_unresponsive = initial_ax.is_some_and(|p| p.ax.app_unresponsive);
    let phase = if saw_unresponsive {
        GATE_PHASE_AX
    } else if initial_ax.is_some_and(|p| p.lock_probe_timed_out) {
        GATE_PHASE_SESSION_LOCK
    } else if initial_ax
        .is_some_and(|p| p.ipc_stop == Some(crate::ax::responsiveness::AxIpcStop::Timeout))
    {
        GATE_PHASE_AX
    } else {
        GATE_PHASE_WINDOWSERVER
    };
    GateRunError::TimedOut {
        phase,
        saw_unresponsive,
    }
}

#[allow(clippy::too_many_arguments)]
async fn gate_background_window_inner(
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
    action: cua_driver_core::background_input::BackgroundAction,
    locked_input: bool,
    initial_window: Option<crate::windows::WindowDescription>,
    initial_ax: Option<PreGatheredAx>,
    allow_cached_window: bool,
    budget_anchor: Option<std::time::Instant>,
    telemetry: Option<&mut GateTelemetry>,
) -> Result<
    Result<BackgroundGateOutcome, BackgroundGateRefusal>,
    cua_driver_core::protocol::ToolResult,
> {
    let needs_competing_keyboard = action_counts_competing_keyboard(action);
    let initial_ax = initial_ax
        .filter(|pre| !locked_input && pre.count_competing_keyboard == needs_competing_keyboard);
    if element_ptr.is_none() && !locked_input {
        if let (Some(desc), Some(pre)) = (&initial_window, &initial_ax) {
            if desc.window_id == window_id && !pre.lock_probe_timed_out && pre.ipc_stop.is_none() {
                use cua_driver_core::background_input::{
                    decide_background_input, BackgroundInputDecision, ExactWindowTarget,
                };
                let facts = crate::ax::exact_target::assemble_background_facts(
                    pid,
                    Some(desc),
                    pre.ax.clone(),
                );
                let target = ExactWindowTarget { pid, window_id };
                if matches!(
                    decide_background_input(target, &facts, action),
                    BackgroundInputDecision::Execute { .. }
                ) {
                    return Ok(Ok(BackgroundGateOutcome {
                        under_lock: false,
                        retried: false,
                        gathers: 1,
                        window: initial_window,
                        focused_window: pre.focused_window,
                        gate_epoch: pre.epoch,
                        gate_windows_epoch: pre.windows_epoch,
                        facts,
                        ax_ms: pre.ax_ms,
                        lock_ms: pre.lock_ms,
                        stop: None,
                    }));
                }
            }
        }
    }
    let started = match (budget_anchor, initial_ax.as_ref().map(|pre| pre.started)) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => std::time::Instant::now(),
    };
    let remaining_hard =
        (started + GATE_HARD_DEADLINE).saturating_duration_since(std::time::Instant::now());
    if remaining_hard.is_zero() {
        let err = zero_budget_gate_error(initial_ax.as_ref());
        if let Some(t) = telemetry {
            if let Some(pre) = initial_ax.as_ref() {
                t.gathers = 1;
                t.ax_ms = Some(pre.ax_ms);
                t.lock_ms = Some(pre.lock_ms);
            }
            t.stop = Some(gate_run_error_stop(err));
        }
        return Err(gate_run_error_to_refusal(pid, window_id, err));
    }
    let pre_telemetry = initial_ax.as_ref().map(|pre| (pre.ax_ms, pre.lock_ms));
    let element_guard =
        element_ptr.map(|ptr| unsafe { crate::ax::snapshot::RetainedElement::retain(ptr) });
    run_gate_bounded(
        pid,
        remaining_hard,
        move |cancel, phase, saw_unresponsive| {
            // Keep `element_guard` owned inside the worker until exit so a hard
            // timeout cannot drop the `AXUIElementRef` under an in-flight IPC.
            let _keep_element = &element_guard;
            decide_background_window_with_bounds(
                pid,
                window_id,
                element_guard.as_ref().map(|guard| guard.as_ptr()),
                action,
                locked_input,
                initial_window,
                initial_ax,
                allow_cached_window,
                Some(started),
                Some(cancel),
                Some(phase),
                Some(saw_unresponsive),
            )
        },
    )
    .await
    .map_err(|err| {
        if let Some(t) = telemetry {
            if let Some((ax_ms, lock_ms)) = pre_telemetry {
                t.gathers = t.gathers.max(1);
                t.ax_ms = Some(ax_ms);
                t.lock_ms = Some(lock_ms);
            }
            t.stop = Some(gate_run_error_stop(err));
        }
        gate_run_error_to_refusal(pid, window_id, err)
    })
}

/// Gates an action the caller already described through `snapshot`, and gives
/// the snapshot the window facts the gate read. When `allow_cached_window` is
/// `true`, optionally reuses a fresh observer-backed `WindowDescriptionCache`
/// entry on the first attempt once live `AXWindows` confirms `window_id`
/// belongs to `pid`. Returns whether the keys go out under a lock.
pub(crate) async fn gate_from_snapshot_with_cached_window(
    snapshot: &mut crate::windows::ActionWindowSnapshot,
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
    action: cua_driver_core::background_input::BackgroundAction,
    locked_input: bool,
    allow_cached_window: bool,
) -> Result<bool, cua_driver_core::protocol::ToolResult> {
    let mut telemetry = GateTelemetry::default();
    gate_from_snapshot_inner(
        snapshot,
        pid,
        window_id,
        element_ptr,
        action,
        locked_input,
        None,
        allow_cached_window,
        None,
        &mut telemetry,
    )
    .await
}

/// Like [`gate_from_snapshot_with_cached_window`], optionally reusing AX facts gathered
/// concurrently with `px_frame` and recording gather/sub-phase telemetry into
/// `telemetry` on admission, refusal, and hard timeout.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn gate_from_snapshot_with_ax(
    snapshot: &mut crate::windows::ActionWindowSnapshot,
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
    action: cua_driver_core::background_input::BackgroundAction,
    locked_input: bool,
    initial_ax: Option<PreGatheredAx>,
    allow_cached_window: bool,
    budget_anchor: Option<std::time::Instant>,
    telemetry: &mut GateTelemetry,
) -> Result<bool, cua_driver_core::protocol::ToolResult> {
    gate_from_snapshot_inner(
        snapshot,
        pid,
        window_id,
        element_ptr,
        action,
        locked_input,
        initial_ax,
        allow_cached_window,
        budget_anchor,
        telemetry,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn gate_from_snapshot_inner(
    snapshot: &mut crate::windows::ActionWindowSnapshot,
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
    action: cua_driver_core::background_input::BackgroundAction,
    locked_input: bool,
    initial_ax: Option<PreGatheredAx>,
    allow_cached_window: bool,
    budget_anchor: Option<std::time::Instant>,
    telemetry: &mut GateTelemetry,
) -> Result<bool, cua_driver_core::protocol::ToolResult> {
    let window = snapshot.cached_window_description(window_id).cloned();
    let gate = gate_background_window_inner(
        pid,
        window_id,
        element_ptr,
        action,
        locked_input,
        window,
        initial_ax,
        allow_cached_window,
        budget_anchor,
        Some(telemetry),
    );
    let outcome = match gate.await? {
        Ok(outcome) => outcome,
        Err(refusal) => {
            telemetry.gathers = refusal.gathers;
            telemetry.ax_ms = Some(refusal.ax_ms);
            telemetry.lock_ms = Some(refusal.lock_ms);
            telemetry.stop = refusal.stop;
            return Err(refusal.into());
        }
    };
    telemetry.gathers = outcome.gathers;
    telemetry.ax_ms = Some(outcome.ax_ms);
    telemetry.lock_ms = Some(outcome.lock_ms);
    telemetry.stop = outcome.stop;
    if outcome.retried {
        snapshot.invalidate_after_mutation();
    }
    if let Some(window) = outcome.window {
        snapshot.seed_window_description(window);
    }
    snapshot.seed_focused_window(outcome.focused_window, outcome.gate_epoch);
    Ok(outcome.under_lock)
}

/// Under `locked_input`: the session is still locked and `window_id` is still
/// its pid's sole on-screen window, as the gate found it. Checked before every
/// key goes out, since a window can open or the Mac unlock mid-call.
pub(crate) fn locked_keys_may_send(pid: i32, window_id: u32) -> bool {
    crate::session::screen_locked_fresh()
        && crate::ax::exact_target::locked_on_screen_siblings(
            window_id,
            crate::windows::pid_on_screen_windows_any_layer(pid),
        ) == Some(0)
}

/// Stops `locked_input` keys that [`locked_keys_may_send`] no longer allows.
pub(crate) const LOCKED_KEYS_STOPPED: &str = "the screen unlocked, or another window of the app \
     came on screen, so no more keys were sent. Check a window screenshot, then retry \
     (without locked_input once unlocked)";

/// Refuses an `x`,`y` target under `locked_input`: the focus click is pointer
/// input, which the lock leaves blind.
pub(crate) fn locked_pixel_refusal(
    pid: i32,
    window_id: u32,
) -> cua_driver_core::protocol::ToolResult {
    background_refusal_result(
        pid,
        window_id,
        &cua_driver_core::background_input::BackgroundRefusal {
            code: cua_driver_core::background_input::refusal_codes::SCREEN_LOCKED,
            reason: "locked_input cannot focus by x,y: the focus click is pointer input, \
                     which the lock leaves blind. Address the window alone"
                .to_owned(),
            advice: None,
        },
    )
}

/// Marks a keyboard result sent under a lock: unverified, nothing could be read.
pub(crate) const UNDER_LOCK_NOTE: &str = " Sent while the screen is locked: the keys went to the app's key window as it was before the lock, and nothing could confirm them; check a window screenshot.";

/// Outcome of focusing a target before dispatching a keyboard tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PixelFocusOutcome {
    /// The target already held keyboard focus, so no focus action or click ran.
    AlreadyFocused,
    /// Focus was requested through accessibility without posting a real click.
    FocusedAx,
    /// The explicit foreground real-click fallback ran.
    Clicked,
}

impl PixelFocusOutcome {
    /// Whether any focus action ran (`false` when the target already held focus).
    pub(crate) fn acted(self) -> bool {
        !matches!(self, Self::AlreadyFocused)
    }
}

/// Next step after issuing a direct `AXFocused = true` write on a resolved
/// target element.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AxFocusFollowup {
    /// Poll the target element for focus confirmation; if confirmation times
    /// out in foreground mode, escalate to the real pixel-click fallback.
    AwaitConfirmation { escalate_on_timeout: bool },
    /// The AX write was rejected in foreground mode; escalate immediately to
    /// the real pixel-click fallback without waiting out the settle window.
    ClickNow,
    /// Background mode cannot escalate to a real foreground click; finish now.
    DoneBackground,
}

fn decide_ax_focus_followup(ax_written: bool, foreground: bool) -> AxFocusFollowup {
    if ax_written {
        AxFocusFollowup::AwaitConfirmation {
            escalate_on_timeout: foreground,
        }
    } else if foreground {
        AxFocusFollowup::ClickNow
    } else {
        AxFocusFollowup::DoneBackground
    }
}

/// Keep an existing selection when the exact target already has focus.
/// A retained web element avoids Chromium's cached hit-test of an enclosing
/// web area. Only foreground delivery may fall back to a real click.
pub(crate) async fn focus_by_pixel(
    state: &Arc<ToolState>,
    click: cua_driver_core::os_backend::FocusClick<'_>,
    foreground: bool,
    target: Option<&crate::ax::snapshot::RetainedElement>,
) -> Result<PixelFocusOutcome, cua_driver_core::protocol::ToolResult> {
    let pid = click.pid as i32;
    let window_id = click.window_id.map(|id| id as u32);
    let (x, y) = click.point;
    let os = backend::Native {
        state: state.clone(),
    };
    let background = window_id.filter(|_| !foreground);
    if let (Some(wid), Some(element)) = (background, target) {
        let action = cua_driver_core::background_input::BackgroundAction::AxSemantic;
        gate_background_window_action(pid, wid, Some(element.as_ptr()), action).await?;
    }
    // The requested field may already hold keyboard focus, for example after
    // a pixel hotkey Cmd+A. Any focus action is then redundant, and the real
    // click fallback would be destructive: Chromium's omnibox hit-tests to an
    // enclosing AXGroup that rejects AXFocused, so the fallback click moved
    // the caret and dropped the selection (#4125).
    let already_focused = match target {
        Some(element) => {
            element_holds_keyboard_focus(pid, window_id, element, true, foreground).await
        }
        None => focused_element_holds_point(pid, window_id, x, y, true).await,
    };
    if already_focused {
        // The focus click below proves its own target.
        if let (Some(wid), None) = (background, target) {
            let action = cua_driver_core::background_input::BackgroundAction::WindowPointer;
            gate_background_window_action(pid, wid, None, action).await?;
        }
        return Ok(PixelFocusOutcome::AlreadyFocused);
    }

    if let Some(element) = target {
        // Suppress any reflexive self-activation during the background AX focus
        // write so a subsequent foreground activation still records the true
        // prior frontmost app and restores it afterward (matching
        // the click handler's background hit-test focus rung).
        let prior_front = crate::key_focus_guard::KEY_FOCUS.prior();
        let write_target = element.clone();
        let ax_written = crate::key_focus_guard::KEY_FOCUS
            .suppressed(
                Some(pid),
                prior_front,
                "focus_by_pixel.AXFocused",
                None,
                || async move {
                    cua_driver_core::desktop_state::spawn_blocking(move || {
                        let err = unsafe {
                            crate::ax::bindings::set_bool_attr_true(
                                write_target.as_ptr() as crate::ax::bindings::AXUIElementRef,
                                "AXFocused",
                            )
                        };
                        if err == crate::ax::bindings::kAXErrorSuccess {
                            true
                        } else {
                            tracing::warn!("AXSetAttribute(AXFocused) returned {err}");
                            false
                        }
                    })
                    .await
                    .unwrap_or(false)
                },
            )
            .await;
        match decide_ax_focus_followup(ax_written, foreground) {
            AxFocusFollowup::AwaitConfirmation {
                escalate_on_timeout,
            } => {
                if await_element_focus(pid, window_id, element, foreground).await
                    || !escalate_on_timeout
                {
                    return Ok(PixelFocusOutcome::FocusedAx);
                }
            }
            AxFocusFollowup::DoneBackground => return Ok(PixelFocusOutcome::FocusedAx),
            AxFocusFollowup::ClickNow => {}
        }
    } else if !foreground || !cua_driver_core::desktop_state::DesktopMode::foreground() {
        // A successful AX write alone cannot confirm renderer focus.
        match click.send(&os, false).await {
            Ok(()) if await_pixel_focus(pid, window_id, x, y).await || !foreground => {
                return Ok(PixelFocusOutcome::FocusedAx)
            }
            Err(refusal) if !foreground => return Err(refusal),
            _ => {}
        }
    }
    click.send(&os, true).await?;
    match target {
        Some(element) => {
            await_element_focus(pid, window_id, element, foreground).await;
        }
        None => {
            await_pixel_focus(pid, window_id, x, y).await;
        }
    }
    Ok(PixelFocusOutcome::Clicked)
}

#[cfg(test)]
mod pixel_focus_refusal_tests {
    use super::*;
    use crate::ax::snapshot::AxSnapshot;
    use cua_driver_core::authorization::PermissionMode;
    use cua_driver_core::observations::NATIVE_WINDOW_PIXELS_ARG;
    use cua_driver_core::protocol::{Content, ToolResult};
    use cua_driver_core::session_authorization::{
        EffectiveAuthorizationContext, SessionAuthorizationRegistry, SessionModeCeiling,
    };
    use cua_driver_core::tool::{Tool, ToolDef};
    use std::time::Duration;

    fn unrestricted_context() -> Arc<EffectiveAuthorizationContext> {
        let ceiling = SessionModeCeiling::for_trusted_sessions(
            [PermissionMode::Unrestricted],
            true,
            Duration::from_secs(60),
            Duration::from_secs(30),
        )
        .unwrap();
        SessionAuthorizationRegistry::with_ceiling(ceiling)
            .compatibility_context(PermissionMode::Unrestricted, None)
            .unwrap()
    }

    fn first_text(result: &ToolResult) -> &str {
        result
            .content
            .iter()
            .find_map(|content| match content {
                Content::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .expect("error text")
    }

    struct SeedSnapshotTool {
        def: ToolDef,
        state: Arc<ToolState>,
    }

    #[async_trait::async_trait]
    impl Tool for SeedSnapshotTool {
        fn def(&self) -> &ToolDef {
            &self.def
        }

        async fn invoke(&self, args: serde_json::Value) -> ToolResult {
            let pid = args["pid"].as_i64().expect("pid") as i32;
            let wid = args["window_id"].as_u64().expect("window_id");
            let session_id = args.get("_session_id").and_then(serde_json::Value::as_str);
            self.state
                .snapshots
                .publish_for_session(pid, wid, AxSnapshot::from_nodes(&[]), session_id, Some(1.0))
                .expect("snapshot published");
            ToolResult::text("seeded")
        }
    }

    fn test_registry(state: Arc<ToolState>) -> ToolRegistry {
        let mut registry = ToolRegistry::new();
        registry.register_session_tools();
        registry.register(Box::new(SeedSnapshotTool {
            def: ToolDef {
                name: "get_window_state".to_owned(),
                description: "seed a test screenshot snapshot for the dispatched session"
                    .to_owned(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "pid": {"type": "integer"},
                        "window_id": {"type": "integer"},
                        "session": {"type": "string"},
                    },
                    "required": ["pid", "window_id"],
                }),
                read_only: true,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
            state: state.clone(),
        }));
        registry.register(Box::new(
            state.tool(cua_driver_core::os_backend::Operation::Click),
        ));
        registry.register(Box::new(
            state.tool(cua_driver_core::os_backend::Operation::TypeText),
        ));
        registry
    }

    #[tokio::test]
    async fn keyboard_pixel_focus_preserves_the_click_refusal_in_both_delivery_modes() {
        // No real window, snapshot, or input: both click rungs must refuse
        // screenshot coordinates before attempting any native delivery.
        let state = Arc::new(ToolState::new(false, true, None));
        let pid = i32::MAX;
        let wid = u32::MAX;
        for foreground in [false, true] {
            let expected = state
                .tool(cua_driver_core::os_backend::Operation::Click)
                .invoke(serde_json::json!({
                    "pid": pid, "window_id": wid, "x": 12, "y": 34,
                    "delivery_mode": if foreground { "foreground" } else { "background" },
                    "action": if foreground { "press" } else { "focus" },
                    "session": "pixel-focus-refusal",
                }))
                .await;
            let structured = expected
                .structured_content
                .as_ref()
                .expect("structured refusal");
            assert_eq!(structured["code"], "screenshot_context_missing");
            assert_eq!(structured["reason"], "window_never_read");
            let actual = focus_by_pixel(
                &state,
                cua_driver_core::os_backend::FocusClick {
                    pid: pid as u32,
                    window_id: Some(wid.into()),
                    point: (12.0, 34.0),
                    parent: &cua_driver_core::call::Call::parse(
                        &serde_json::json!({"session":"pixel-focus-refusal"}),
                    ),
                    native: false,
                },
                foreground,
                None,
            )
            .await
            .expect_err("unread screenshot coordinates must not reach keyboard delivery");
            assert_eq!(
                serde_json::to_value(actual).unwrap(),
                serde_json::to_value(expected).unwrap(),
                "foreground={foreground}: preserve the entire refusal, including recovery guidance",
            );
        }
    }

    #[tokio::test]
    async fn native_pixel_focus_preserves_the_click_refusal_in_both_delivery_modes() {
        // Native window pixels skip the screenshot-context gate and hit the
        // live-frame refusal instead; both rungs must return it intact.
        let state = Arc::new(ToolState::new(false, true, None));
        let pid = i32::MAX;
        let wid = u32::MAX;
        for foreground in [false, true] {
            let mut click_args = serde_json::json!({
                "pid": pid, "window_id": wid, "x": 12, "y": 34,
                "delivery_mode": if foreground { "foreground" } else { "background" },
                "action": if foreground { "press" } else { "focus" },
                "session": "pixel-focus-refusal-native",
            });
            click_args[NATIVE_WINDOW_PIXELS_ARG] = serde_json::json!(true);
            let expected = state
                .tool(cua_driver_core::os_backend::Operation::Click)
                .invoke(click_args)
                .await;
            let structured = expected
                .structured_content
                .as_ref()
                .expect("structured refusal");
            assert_eq!(structured["code"], "px_window_not_found");
            let actual = focus_by_pixel(
                &state,
                cua_driver_core::os_backend::FocusClick {
                    pid: pid as u32,
                    window_id: Some(wid.into()),
                    point: (12.0, 34.0),
                    parent: &cua_driver_core::call::Call::parse(
                        &serde_json::json!({"session":"pixel-focus-refusal-native"}),
                    ),
                    native: true,
                },
                foreground,
                None,
            )
            .await
            .expect_err("native pixels for a missing window must not reach keyboard delivery");
            assert_eq!(
                serde_json::to_value(actual).unwrap(),
                serde_json::to_value(expected).unwrap(),
                "foreground={foreground}: preserve the native-pixel refusal verbatim",
            );
        }
    }

    #[tokio::test]
    async fn type_text_dispatch_preserves_pixel_focus_refusal_and_recovery_guidance() {
        let state = Arc::new(ToolState::new(false, true, None));
        let registry = test_registry(state);
        let ctx = unrestricted_context();
        let pid = i32::MAX;
        let wid = u32::MAX;

        // Background without window_id reaches the background focus rung;
        // foreground with window_id bypasses the background gate and reaches
        // the foreground fallback rung.
        for (foreground, window_id) in [(false, None), (true, Some(wid))] {
            let delivery_mode = if foreground {
                "foreground"
            } else {
                "background"
            };
            let action = if foreground { "press" } else { "focus" };
            let mut click_args = serde_json::json!({
                "pid": pid,
                "x": 12,
                "y": 34,
                "delivery_mode": delivery_mode,
                "action": action,
                "session": format!("pixel-focus-click-{delivery_mode}"),
            });
            let mut type_args = serde_json::json!({
                "pid": pid,
                "x": 12,
                "y": 34,
                "text": "hello",
                "delivery_mode": delivery_mode,
                "session": format!("pixel-focus-type-{delivery_mode}"),
            });
            if let Some(id) = window_id {
                click_args["window_id"] = serde_json::json!(id);
                type_args["window_id"] = serde_json::json!(id);
            }

            let expected = registry
                .invoke_with_context("click", click_args, ctx.clone())
                .await;
            let actual = registry
                .invoke_with_context("type_text", type_args, ctx.clone())
                .await;

            assert_eq!(actual.is_error, Some(true), "delivery_mode={delivery_mode}");
            assert!(
                !first_text(&actual).contains("focus pixel-click"),
                "delivery_mode={delivery_mode}: refusal text must not be masked: {}",
                first_text(&actual),
            );
            let structured = actual
                .structured_content
                .as_ref()
                .expect("structured refusal");
            assert_eq!(structured["code"], "screenshot_context_missing");
            assert_eq!(structured["reason"], "window_never_read");
            assert!(
                structured["hint"]
                    .as_str()
                    .is_some_and(|hint| !hint.is_empty()),
                "delivery_mode={delivery_mode}: preserve producer hint",
            );
            assert_eq!(
                serde_json::to_value(actual).unwrap(),
                serde_json::to_value(expected).unwrap(),
                "delivery_mode={delivery_mode}: preserve the full dispatched refusal",
            );
        }

        // Once a screenshot frame exists for the session, a click refuses
        // with px_window_not_found, whose own text names the recovery.
        let session = "pixel-focus-type-missing-window";
        let seed = registry
            .invoke_with_context(
                "get_window_state",
                serde_json::json!({ "pid": pid, "window_id": wid, "session": session }),
                ctx.clone(),
            )
            .await;
        assert_ne!(seed.is_error, Some(true));

        let actual = registry
            .invoke_with_context(
                "type_text",
                serde_json::json!({
                    "pid": pid,
                    "window_id": wid,
                    "x": 12,
                    "y": 34,
                    "text": "hello",
                    "delivery_mode": "foreground",
                    "session": session,
                }),
                ctx,
            )
            .await;
        assert_eq!(actual.is_error, Some(true));
        assert!(
            !first_text(&actual).contains("focus pixel-click"),
            "refusal text must not be masked: {}",
            first_text(&actual),
        );
        let structured = actual
            .structured_content
            .as_ref()
            .expect("structured refusal");
        assert_eq!(structured["code"], "px_window_not_found");
        assert!(
            first_text(&actual).contains("list_windows"),
            "the refusal must name the recovery: {}",
            first_text(&actual),
        );
    }
}

/// Longest a pixel focus-click waits for the focused element to cover its
/// point before the keystrokes go out.
const PX_FOCUS_SETTLE: std::time::Duration = std::time::Duration::from_millis(120);
const PX_FOCUS_POLL: std::time::Duration = std::time::Duration::from_millis(10);

/// Wait up to [`PX_FOCUS_SETTLE`] for `target` (or a descendant of it) to
/// acquire keyboard focus without issuing a coordinate hit-test; whether it did.
async fn await_element_focus(
    pid: i32,
    window_id: Option<u32>,
    target: &crate::ax::snapshot::RetainedElement,
    foreground: bool,
) -> bool {
    cua_driver_core::pacing::poll_after(PX_FOCUS_SETTLE, PX_FOCUS_POLL, || {
        element_holds_keyboard_focus(pid, window_id, target, false, foreground)
    })
    .await
}

/// Async wrapper around [`element_ptr_holds_keyboard_focus_sync`].
async fn element_holds_keyboard_focus(
    pid: i32,
    window_id: Option<u32>,
    target: &crate::ax::snapshot::RetainedElement,
    require_window: bool,
    foreground: bool,
) -> bool {
    let target = target.clone();
    cua_driver_core::desktop_state::spawn_blocking(move || unsafe {
        element_ptr_holds_keyboard_focus_sync(
            pid,
            window_id,
            target.as_ptr(),
            require_window,
            foreground,
        )
    })
    .await
    .unwrap_or(false)
}

/// Whether `target_ptr` (or a descendant of it) currently holds keyboard focus
/// for `pid`, without issuing a coordinate hit-test.
///
/// With `require_window`, a focused element belonging to another window is
/// rejected and `target_ptr` itself must belong to `window_id` when its own
/// `AXFocused` attribute is accepted. In foreground mode (`require_app_focus`),
/// only the app's `AXFocusedUIElement` counts so a stale or background-only
/// `AXFocused` attribute on a web node cannot suppress the foreground click
/// fallback or post-activation re-focus. In background mode, `target_ptr`'s own
/// `AXFocused == true` is also accepted for WebKit/Tauri views whose
/// `AXFocusedUIElement` omits the DOM control while inactive.
///
/// # Safety
///
/// `target_ptr` must be a valid, live `AXUIElementRef` for the duration of the call.
pub(crate) unsafe fn element_ptr_holds_keyboard_focus_sync(
    pid: i32,
    window_id: Option<u32>,
    target_ptr: usize,
    require_window: bool,
    require_app_focus: bool,
) -> bool {
    let target = target_ptr as crate::ax::bindings::AXUIElementRef;
    let in_window = |element| match window_id {
        Some(wid) if require_window => {
            crate::ax::exact_target::element_window_id(element).is_some_and(|window| window.is(wid))
        }
        _ => true,
    };
    let focused = crate::ax::bindings::focused_element_of_pid(pid);
    let focused_in_other_window = focused
        .as_ref()
        .is_some_and(|focused| !in_window(**focused));
    let focused_is_target_or_descendant = !focused_in_other_window
        && focused
            .is_some_and(|focused| crate::ax::bindings::is_self_or_ancestor(*focused, target));
    let target_reports_focus = !focused_in_other_window
        && !focused_is_target_or_descendant
        && !require_app_focus
        && in_window(target)
        && crate::ax::bindings::copy_bool_attr(target, "AXFocused") == Some(true);
    element_focus_matches(ElementFocusEvidence {
        focused_in_other_window,
        focused_is_target_or_descendant,
        target_reports_focus,
        require_app_focus,
    })
}

/// What the accessibility tree says about keyboard focus on a resolved target element.
#[derive(Clone, Copy, Debug)]
struct ElementFocusEvidence {
    /// The app's `AXFocusedUIElement` belongs to a different window than requested.
    focused_in_other_window: bool,
    /// The app's `AXFocusedUIElement` is the target element or a descendant of it.
    focused_is_target_or_descendant: bool,
    /// The target element itself belongs to the requested window (when required)
    /// and reports `AXFocused == true`.
    target_reports_focus: bool,
    /// Require the app's `AXFocusedUIElement` rather than `target.AXFocused` alone.
    require_app_focus: bool,
}

fn element_focus_matches(evidence: ElementFocusEvidence) -> bool {
    !evidence.focused_in_other_window
        && (evidence.focused_is_target_or_descendant
            || (!evidence.require_app_focus && evidence.target_reports_focus))
}

/// Wait up to [`PX_FOCUS_SETTLE`] for the focus-click to land on the point;
/// whether it did.
async fn await_pixel_focus(pid: i32, window_id: Option<u32>, x: f64, y: f64) -> bool {
    cua_driver_core::pacing::poll_after(PX_FOCUS_SETTLE, PX_FOCUS_POLL, || {
        pixel_focus_landed(pid, window_id, x, y)
    })
    .await
}

/// Confirm that a focus pixel-click actually moved the application's focused
/// element onto the clicked point.
///
/// The background focus-click reports `effect:"unverifiable"`, so this is the
/// read-back that lets [`focus_by_pixel`] decide whether the cheap rung worked
/// or the real-click fallback is still required. It reuses the same
/// window-local-pixels → screen translation the click itself used, so the
/// comparison is in one coordinate space.
///
/// Returns `false` whenever the answer cannot be established (no window id,
/// untranslatable frame, unreadable focused element or rect). That is the
/// conservative direction: an unprovable focus escalates to the stronger rung
/// rather than being reported as success.
async fn pixel_focus_landed(pid: i32, window_id: Option<u32>, x: f64, y: f64) -> bool {
    focused_element_holds_point(pid, window_id, x, y, false).await
}

/// Whether the application's focused element holds keyboard focus at the
/// window-local pixel `(x, y)` of `window_id` (see [`focus_holds_pixel`]).
/// With `require_window`, the focused and hit-tested elements must also belong
/// to that exact window, so focus held by a same-process sibling window that
/// overlaps the point never counts as the requested target. Unprovable answers
/// are `false`.
async fn focused_element_holds_point(
    pid: i32,
    window_id: Option<u32>,
    x: f64,
    y: f64,
    require_window: bool,
) -> bool {
    use crate::ax::bindings::{
        copy_bool_attr, copy_string_attr, element_at_screen_position, element_screen_rect,
        focused_element_of_pid, Ax,
    };
    use crate::ax::tree::is_web_content_role;
    let Some(wid) = window_id else {
        return false;
    };
    tokio::task::spawn_blocking(move || {
        let Ok(frame) = px_frame::resolve_window_px_frame(wid) else {
            return false;
        };
        let ((screen_x, screen_y), _) = frame.to_screen(x, y);
        unsafe {
            let in_window = |element: &Ax| {
                !require_window
                    || crate::ax::exact_target::element_window_id(**element)
                        .is_some_and(|window| window.is(wid))
            };
            let Some(focused) = focused_element_of_pid(pid).filter(in_window) else {
                return false;
            };
            let focused_role = copy_string_attr(*focused, "AXRole");
            let hit = element_at_screen_position(pid, screen_x, screen_y).filter(in_window);
            let hit = hit.as_ref();
            let focused_within_hit =
                hit.is_some_and(|hit| crate::ax::bindings::is_self_or_ancestor(*focused, **hit));
            let hit_reports_focus =
                hit.is_some_and(|hit| copy_bool_attr(**hit, "AXFocused") == Some(true));
            let hit_is_web_document = (focused_within_hit || hit_reports_focus)
                && hit
                    .and_then(|hit| copy_string_attr(**hit, "AXRole"))
                    .as_deref()
                    .is_some_and(is_web_content_role);
            let evidence = PixelFocusEvidence {
                focused_covers_point: element_screen_rect(*focused)
                    .is_some_and(|rect| point_within_rect(rect, screen_x, screen_y)),
                focused_within_hit,
                focused_is_text_input: focused_role
                    .as_deref()
                    .is_some_and(type_text::is_text_input_role),
                focused_is_web_document: focused_role.as_deref().is_some_and(is_web_content_role),
                hit_reports_focus,
                hit_is_web_document,
            };
            focus_holds_pixel(evidence)
        }
    })
    .await
    .unwrap_or(false)
}

/// What the accessibility tree says about keyboard focus at a pixel.
#[derive(Clone, Copy, Debug)]
struct PixelFocusEvidence {
    /// The application's focused element's rect contains the point.
    focused_covers_point: bool,
    /// The focused element is the element hit-tested at the point, or inside
    /// it (Chromium's omnibox hit-tests to an enclosing `AXGroup`).
    focused_within_hit: bool,
    /// The focused element has a text input role.
    focused_is_text_input: bool,
    /// The focused element is a web document root (`AXWebArea` /
    /// `AXDocumentWeb`), which Chromium reports when `document.activeElement`
    /// is `body`.
    focused_is_web_document: bool,
    /// The element hit-tested at the point reports `AXFocused` itself.
    hit_reports_focus: bool,
    /// The element hit-tested at the point is a web document root
    /// (`AXWebArea` / `AXDocumentWeb`), e.g. Chromium's `CachingAsyncHitTest`
    /// returning a cached `AXWebArea` whose bounds cover the viewport after
    /// `flush_pending_web_updates` hit-tests empty space (#9747).
    hit_is_web_document: bool,
}

/// Keyboard focus holds a pixel when the field there has it. A focused element
/// whose rect merely encloses the point is not enough: Firefox reports its page
/// document as focused while an input inside it is not, and keys sent then
/// reach the document instead of the input (#5384). So the focused element must
/// also be the hit-tested element (or inside it), or itself be a text input
/// (whose hit-test can return one of its own text runs). The hit-tested
/// element reporting `AXFocused` is enough on its own.
///
/// A web document root (`AXWebArea` / `AXDocumentWeb`) never satisfies either
/// side on its own: when `document.activeElement` is `body`, Chromium reports
/// `AXWebArea` as both `AXFocusedUIElement` and `AXFocused=true`, and its
/// `CachingAsyncHitTest` returns that same `AXWebArea` for any point inside the
/// viewport while `last_hover_bounds_` holds a prior midpoint hit-test (#9747).
fn focus_holds_pixel(evidence: PixelFocusEvidence) -> bool {
    (evidence.hit_reports_focus && !evidence.hit_is_web_document)
        || (evidence.focused_covers_point
            && !evidence.focused_is_web_document
            && ((evidence.focused_within_hit && !evidence.hit_is_web_document)
                || evidence.focused_is_text_input))
}

/// Whether `[x, y, width, height]` (screen coordinates, top-left origin)
/// contains the point. A degenerate rect never contains anything, so an app
/// reporting a zero-sized focused element escalates rather than false-confirms.
fn point_within_rect([rx, ry, rw, rh]: [f64; 4], x: f64, y: f64) -> bool {
    rw > 0.0 && rh > 0.0 && x >= rx && x < rx + rw && y >= ry && y < ry + rh
}

/// Default long-edge cap for screenshots; see [`DriverConfig::max_image_dimension`].
pub const DEFAULT_MAX_IMAGE_DIMENSION: u32 = 1366;

/// Convert uncapped native pixels from `get_desktop_state` into logical points.
/// Capped coordinates are scaled back by `desktop_capture_scale` at dispatch.
pub fn desktop_screenshot_point(x: f64, y: f64) -> (f64, f64) {
    let ratio = get_desktop_state::main_screen_size().map_or(1.0, |(_, _, s)| s);
    desktop_screenshot_point_for_scale(x, y, ratio)
}

pub(crate) fn desktop_screenshot_point_for_scale(x: f64, y: f64, scale_factor: f64) -> (f64, f64) {
    (x / scale_factor, y / scale_factor)
}

/// Shared state passed to all tools.
pub struct ToolState {
    pub snapshots: Arc<Snapshots>,
    pub cursor_registry: Arc<CursorRegistry>,
    pub(crate) capture_bindings: Arc<capture_binding::MacCaptureBindings>,
    /// Global, disk-persisted config — the base layer and the only one the
    /// anonymous session / CLI writes.
    pub config: Arc<std::sync::RwLock<DriverConfig>>,
    /// Per-MCP-session in-memory config overrides layered over `config`.
    pub session_config: Arc<SessionConfigRegistry>,
    /// Whether the runtime owner installed the AppKit main-thread cursor
    /// overlay facility. Imported SDK runtimes deliberately leave this false;
    /// explicit cursor-overlay methods must refuse instead of reporting a
    /// successful no-op.
    pub cursor_overlay_available: bool,
    /// Why `cursor_overlay_available` was computed as `false` at registration.
    pub(crate) cursor_overlay_unavailable_reason:
        Option<cua_driver_core::agent_cursor::OverlayUnavailableReason>,
    /// Direct and embedded hosts own TCC request UX. Their runtime may inspect
    /// permission state but must not raise Cua-owned prompts.
    pub host_owns_permission_ux: bool,
    /// Advisory host identity for permission diagnostics only.
    pub host_bundle_id: Option<String>,
}

impl Default for ToolState {
    fn default() -> Self {
        Self::new(false, false, None)
    }
}

impl ToolState {
    fn new(
        cursor_overlay_available: bool,
        host_owns_permission_ux: bool,
        host_bundle_id: Option<String>,
    ) -> Self {
        Self::new_with_runtime_services(
            Arc::new(cua_driver_core::capture_runtime::CaptureService::default()),
            cursor_overlay_available,
            None,
            host_owns_permission_ux,
            host_bundle_id,
        )
    }

    fn new_with_runtime_services(
        capture_service: Arc<cua_driver_core::capture_runtime::CaptureService>,
        cursor_overlay_available: bool,
        cursor_overlay_unavailable_reason: Option<
            cua_driver_core::agent_cursor::OverlayUnavailableReason,
        >,
        host_owns_permission_ux: bool,
        host_bundle_id: Option<String>,
    ) -> Self {
        let cursor_overlay_unavailable_reason = if cursor_overlay_available {
            None
        } else {
            Some(cursor_overlay_unavailable_reason.unwrap_or(
                cua_driver_core::agent_cursor::OverlayUnavailableReason::NotEnabledByHost,
            ))
        };
        Self {
            snapshots: Arc::new(Snapshots::new()),
            cursor_registry: Arc::new(CursorRegistry::new()),
            capture_bindings: Arc::new(capture_binding::MacCaptureBindings::new(capture_service)),
            // Load persisted config from ~/.cua-driver/config.json so that
            // `cua-driver config set` changes carry over into MCP sessions.
            config: Arc::new(std::sync::RwLock::new(DriverConfig::load(
                get_window_state::WALK_LIMITS,
                DEFAULT_MAX_IMAGE_DIMENSION,
            ))),
            session_config: Arc::default(),
            cursor_overlay_available,
            cursor_overlay_unavailable_reason,
            host_owns_permission_ux,
            host_bundle_id,
        }
    }

    pub(crate) fn cursor_overlay_unavailable(&self) -> cua_driver_core::protocol::ToolResult {
        self.cursor_overlay_unavailable_reason
            .unwrap_or(cua_driver_core::agent_cursor::OverlayUnavailableReason::NotEnabledByHost)
            .refusal(cua_driver_contract::Platform::Macos)
    }
}

pub(super) fn screenshot_scale(
    state: &ToolState,
    call: &cua_driver_core::call::Call,
    pid: i32,
    window_id: Option<u32>,
) -> Result<f64, cua_driver_core::protocol::ToolResult> {
    state
        .snapshots
        .screenshot_scale(pid, window_id.map(u64::from), call)
}

/// Register all macOS tools into the registry.
pub fn register_all(
    registry: &mut ToolRegistry,
    cursor_overlay_available: bool,
    host_owns_permission_ux: bool,
    host_bundle_id: Option<String>,
) {
    register_all_with_overlay_reason(
        registry,
        cursor_overlay_available,
        None,
        host_owns_permission_ux,
        host_bundle_id,
    );
}

pub(crate) fn register_all_with_overlay_reason(
    registry: &mut ToolRegistry,
    cursor_overlay_available: bool,
    cursor_overlay_unavailable_reason: Option<
        cua_driver_core::agent_cursor::OverlayUnavailableReason,
    >,
    host_owns_permission_ux: bool,
    host_bundle_id: Option<String>,
) {
    // Bound every accessibility request this process makes, including ones
    // from elements no caller sets a timeout on, so one blocked app cannot
    // hold a tool for the system's longer default.
    crate::ax::responsiveness::install_default_messaging_timeout();
    crate::session::install_screen_lock_observer();
    // Off unless the operator asked for it and Input Monitoring is already
    // granted; never prompts. Unarmed, dispatch is exactly as before.
    let _ = crate::input::preemption::arm_if_requested();
    cua_driver_core::desktop_state::desktop().install(crate::events::watch);
    let state = Arc::new(ToolState::new_with_runtime_services(
        registry.capture_service(),
        cursor_overlay_available,
        cursor_overlay_unavailable_reason,
        host_owns_permission_ux,
        host_bundle_id,
    ));
    registry.set_observations(state.snapshots.clone());
    cursor_overlay::tools::bind_sessions(
        registry,
        state.cursor_registry.clone(),
        &crate::cursor::overlay::OVERLAY,
        crate::cursor::overlay::remove_cursor,
        crate::cursor::overlay::revive_cursor,
    );
    if cua_driver_core::tool::current_dispatch_runtime_scope().is_some() {
        let bindings = state.capture_bindings.clone();
        registry.retain_runtime_cleanup(move || bindings.retire_runtime());
    }
    cua_driver_core::observations::register_runtime_store(&state.snapshots);
    cua_driver_core::video::set_video_backend(crate::video_sckit::start);

    let sessions = state.session_config.clone();
    let bindings = state.capture_bindings.clone();
    registry.retain_hook(cua_driver_core::session::register_scoped_session_end_hook(
        move |id| {
            sessions.clear(id);
            bindings.retire_session(id);
        },
    ));

    let pid_window_candidates: WindowTargetCandidates = Arc::new(pid_window_target_candidates);
    use cua_driver_core::os_backend::{self, Operation::*};
    os_backend::register(
        registry,
        backend::Native {
            state: state.clone(),
        },
        Arc::new(clipboard::MacosClipboard::new()),
        (
            Kill,
            handler(agent_display::def(), agent_display::agent_display),
        ),
        |tool| match tool.operation {
            TypeText | PressKey => pid_keyboard_guarded(tool, &pid_window_candidates),
            Activate | Click | Hover | Drag | SetValue | Scroll => {
                pid_window_guarded(tool, &pid_window_candidates)
            }
            _ => Box::new(tool),
        },
    );
    registry.register(Box::new(check_permissions::CheckPermissionsTool::new(
        state.clone(),
    )));
    // `health_report` — single-call end-to-end diagnostics. Stable
    // schema_version="1" contract aimed at downstream consumers who must
    // not have to know cua-driver internals. Provider is platform-specific; tool plumbing is in
    // `cua_driver_core::health_report`.
    registry.register(Box::new(
        cua_driver_core::health_report::HealthReportTool::new(Arc::new(
            health_report::MacosHealthProvider,
        )),
    ));
    let cursors = state.cursor_registry.clone();
    cua_driver_core::config_tools::register(
        registry,
        state.config.clone(),
        Some(state.session_config.clone()),
        get_window_state::WALK_LIMITS,
        cursor_overlay::cursor_options::SavedCursorDefaults,
        move |args| {
            cursors
                .get(&cursor_tools::resolve_cursor_key(
                    &cua_driver_core::call::Call::parse(args),
                ))
                .or_else(|| cursors.get("default"))
                .is_none_or(|cursor| cursor.config.enabled)
        },
    );
    let browser_engine = cua_driver_core::browser::BrowserEngine::new_with_runtime_services(
        Arc::new(crate::browser::MacOsBrowserPlatform),
        registry.approval_broker(),
        registry.protected_resource_ownership(),
    );
    cua_driver_core::browser::register_browser_tools(&browser_engine, registry);
    // Recording and session lifecycle tools are platform-independent.
    registry.register_recording_tools();
    registry.register_session_tools();
}

#[cfg(test)]
mod open_menu_refusal_tests {
    use super::{background_refusal_result, decide_with_open_menu};
    use cua_driver_core::background_input::{
        decide_background_input, BackgroundAction, BackgroundInputDecision, BackgroundTargetFacts,
        ElementAncestry, ExactWindowTarget, WindowServerOwnership,
    };

    const TARGET: ExactWindowTarget = ExactWindowTarget {
        pid: 42,
        window_id: 7,
    };
    const ACTIONS: [BackgroundAction; 4] = [
        BackgroundAction::AxSemantic,
        BackgroundAction::WindowPointer,
        BackgroundAction::InsertText,
        BackgroundAction::GenericKey,
    ];

    fn facts(element: ElementAncestry, screen_locked: bool) -> BackgroundTargetFacts {
        BackgroundTargetFacts {
            window_server: WindowServerOwnership::SamePid,
            ax_window_present: true,
            target_minimized: Some(false),
            app_hidden: Some(false),
            competing_keyboard_destinations: 0,
            element,
            screen_locked,
            locked_on_screen_siblings: None,
            app_unresponsive: false,
        }
    }

    #[test]
    fn an_open_parentless_menu_recommends_foreground() {
        let decision = decide_with_open_menu(
            TARGET,
            &facts(ElementAncestry::Unproven, false),
            BackgroundAction::AxSemantic,
            true,
        );
        let BackgroundInputDecision::Refuse(refusal) = decision else {
            panic!("an unproven element must stay refused, got {decision:?}");
        };
        let result = background_refusal_result(42, 7, &refusal);
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], "element_outside_target_window");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["escalation"]["recommended"], "foreground");
        let reason = structured["reason"].as_str().unwrap();
        assert!(reason.contains("take a fresh get_window_state snapshot"));
        assert!(reason.contains("a menu of this app is still on screen"));
        assert!(reason.contains("delivery_mode \"foreground\""));
    }

    #[test]
    fn admission_and_other_refusals_are_unchanged() {
        for element in [
            ElementAncestry::NotAddressed,
            ElementAncestry::ProvenDescendant,
            ElementAncestry::ProvenSemanticOnly,
            ElementAncestry::OutsideTargetWindow,
            ElementAncestry::Unproven,
        ] {
            for screen_locked in [false, true] {
                let facts = facts(element, screen_locked);
                for action in ACTIONS {
                    let plain = decide_background_input(TARGET, &facts, action);
                    let closed = decide_with_open_menu(TARGET, &facts, action, false);
                    assert_eq!(closed, plain, "{element:?} {action:?}");
                    let open = decide_with_open_menu(TARGET, &facts, action, true);
                    assert_eq!(
                        open.is_execute(),
                        plain.is_execute(),
                        "{element:?} {action:?}"
                    );
                    if screen_locked {
                        assert_eq!(open, plain, "screen_locked keeps its refusal");
                    }
                }
            }
        }
    }
}

/// Input addressed to a process that draws a security prompt is refused
/// before the tool does anything else, in every mode but unrestricted.
/// Removing the pid guard from any of these routes fails here.
#[cfg(test)]
mod security_prompt_target_tests {
    use super::*;
    use crate::security_prompt::fixture::{PromptShown, PROMPT_PID};
    use cua_driver_core::security_prompt::{ALLOW_ARG, SECURITY_PROMPT_PROTECTED};
    use cua_driver_core::tool::Tool;

    fn tools() -> Vec<(&'static str, Box<dyn Tool>, serde_json::Value)> {
        let state = Arc::new(ToolState::new(false, false, None));
        let pid = PROMPT_PID;
        vec![
            (
                "click",
                Box::new(state.tool(cua_driver_core::os_backend::Operation::Click)),
                serde_json::json!({"pid": pid, "window_id": 1, "x": 5, "y": 5}),
            ),
            (
                "hover",
                Box::new(state.tool(cua_driver_core::os_backend::Operation::Hover)),
                serde_json::json!({"pid": pid, "window_id": 1, "x": 5, "y": 5}),
            ),
            (
                "scroll",
                Box::new(state.tool(cua_driver_core::os_backend::Operation::Scroll)),
                serde_json::json!({"pid": pid, "window_id": 1, "direction": "down"}),
            ),
            (
                "drag",
                Box::new(state.tool(cua_driver_core::os_backend::Operation::Drag)),
                serde_json::json!({"pid": pid, "window_id": 1, "from_x": 1, "from_y": 1, "to_x": 2, "to_y": 2}),
            ),
            (
                "type_text",
                Box::new(state.tool(cua_driver_core::os_backend::Operation::TypeText)),
                serde_json::json!({"pid": pid, "window_id": 1, "text": "x"}),
            ),
            (
                "press_key",
                Box::new(state.tool(cua_driver_core::os_backend::Operation::PressKey)),
                serde_json::json!({"pid": pid, "window_id": 1, "key": "return"}),
            ),
            (
                "set_value",
                Box::new(state.tool(cua_driver_core::os_backend::Operation::SetValue)),
                serde_json::json!({"pid": pid, "window_id": 1, "element_index": 0, "value": "x"}),
            ),
            (
                "invoke_menu",
                Box::new(state.tool(cua_driver_core::os_backend::Operation::Menu)),
                serde_json::json!({"pid": pid, "window_id": 1, "path": ["File", "Close"]}),
            ),
        ]
    }

    fn code(result: &cua_driver_core::protocol::ToolResult) -> Option<String> {
        let structured = result.structured_content.as_ref()?;
        structured
            .pointer("/refusal/code")
            .or_else(|| structured.get("code"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    }

    #[tokio::test]
    async fn input_addressed_to_a_prompt_owner_is_refused() {
        let _prompt = PromptShown::start();
        for (name, tool, args) in tools() {
            let result = tool.invoke(args).await;
            assert_eq!(result.is_error, Some(true), "{name}");
            assert_eq!(
                code(&result).as_deref(),
                Some(SECURITY_PROMPT_PROTECTED),
                "{name}: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn unrestricted_mode_lets_the_call_past_the_prompt_guard() {
        let _prompt = PromptShown::start();
        for (name, tool, mut args) in tools() {
            args[ALLOW_ARG] = serde_json::json!(true);
            let result = tool.invoke(args).await;
            // The fixture pid is not a real process, so the call fails later
            // for that reason; it must not fail for the prompt.
            assert_ne!(
                code(&result).as_deref(),
                Some(SECURITY_PROMPT_PROTECTED),
                "{name}: {result:?}"
            );
        }
    }
}

#[cfg(test)]
mod cursor_overlay_facility_tests {
    use super::*;
    use cua_driver_core::tool::Tool;

    fn assert_facility_unavailable(result: cua_driver_core::protocol::ToolResult) {
        assert_eq!(result.is_error, Some(true));
        let refusal = result
            .structured_content
            .and_then(|value| value.get("refusal").cloned())
            .expect("structured refusal");
        assert_eq!(refusal["code"], "facility_unavailable");
        assert_eq!(refusal["facility"], "macos_cursor_overlay");
    }

    #[tokio::test]
    async fn cursor_control_refuses_without_main_thread_host_facility() {
        let state = Arc::new(ToolState::new(false, true, None));
        let result = state
            .tool(cua_driver_core::os_backend::Operation::SetCursor)
            .invoke(serde_json::json!({"enabled": true, "session": "test"}))
            .await;
        assert_facility_unavailable(result);
        assert!(
            state.cursor_registry.get("test").is_none(),
            "refused enable must not mutate cursor_registry"
        );

        let state_result = state
            .tool(cua_driver_core::os_backend::Operation::CursorState)
            .invoke(serde_json::json!({"session": "test"}))
            .await;
        let refusal = state_result
            .structured_content
            .as_ref()
            .and_then(|value| value.get("refusal"))
            .expect("structured refusal");
        assert_eq!(refusal["reason"], "not_enabled_by_host");
        assert_facility_unavailable(state_result);
    }

    #[tokio::test]
    async fn cursor_control_reports_no_graphic_access_reason_when_headless() {
        use cua_driver_core::agent_cursor::OverlayUnavailableReason;
        let state = Arc::new(ToolState::new_with_runtime_services(
            Arc::new(cua_driver_core::capture_runtime::CaptureService::default()),
            false,
            Some(OverlayUnavailableReason::NoGraphicAccess),
            false,
            None,
        ));
        let enabled = state
            .tool(cua_driver_core::os_backend::Operation::SetCursor)
            .invoke(serde_json::json!({"enabled": true, "session": "headless"}))
            .await;
        assert_eq!(
            enabled.structured_content.as_ref().unwrap()["refusal"]["reason"],
            "no_graphic_access"
        );
        assert_facility_unavailable(enabled);

        let queried = state
            .tool(cua_driver_core::os_backend::Operation::CursorState)
            .invoke(serde_json::json!({"session": "headless"}))
            .await;
        assert_eq!(
            queried.structured_content.as_ref().unwrap()["refusal"]["reason"],
            "no_graphic_access"
        );
        assert_facility_unavailable(queried);
    }

    #[tokio::test]
    async fn window_cursor_move_refuses_without_main_thread_host_facility() {
        let state = Arc::new(ToolState::new(false, true, None));
        let result = state
            .tool(cua_driver_core::os_backend::Operation::Hover)
            .invoke(serde_json::json!({"x": 10, "y": 20, "session": "test"}))
            .await;
        assert_facility_unavailable(result);
    }
}

#[cfg(test)]
mod focus_click_tests {
    use crate::ax::snapshot::AxSnapshot;
    use cua_driver_core::{observations::Observations, os_backend::FocusClick};

    #[test]
    fn a_web_element_point_is_not_rescaled_by_the_screenshot_ratio() {
        // #9155: web_ax_focus_point returns native window pixels. Without the
        // marker, the driver multiplied them by the last screenshot's downscale
        // ratio (a miss), or refused when the latest read had no screenshot.
        let store = Observations::new();
        let scale = |native| {
            let click = FocusClick {
                pid: 1,
                window_id: Some(2),
                point: (280.0, 510.0),
                parent: &Default::default(),
                native,
            };
            store.screenshot_scale(1, Some(2), &click.call(false))
        };
        assert_eq!(scale(true).unwrap(), 1.0);
        let refusal = scale(false).unwrap_err().structured_content.unwrap();
        assert_eq!(refusal["code"], "screenshot_context_missing");
        store.publish_for_session(1, 2, AxSnapshot::from_nodes(&[]), None, Some(2.5));
        assert_eq!(scale(true).unwrap(), 1.0);
        assert_eq!(scale(false).unwrap(), 2.5);
    }
}

// RecordingSession lives in cua-driver-core, but its `start()` pulls in the
// macOS cursor sampler (CoreGraphics), so the start-guard test runs here in
// platform-macos where build.rs links the frameworks — the core crate's test
// binary has no CoreGraphics linkage.
#[cfg(test)]
mod pixel_focus_readback_tests {
    use super::{
        decide_ax_focus_followup, element_focus_matches, focus_holds_pixel, point_within_rect,
        AxFocusFollowup, ElementFocusEvidence, PixelFocusEvidence, PixelFocusOutcome,
    };

    #[test]
    fn a_focused_container_around_the_point_does_not_hold_it() {
        // Firefox (#5384): the page document has focus and its rect encloses
        // the input at the point, but the input itself is not focused. Typing
        // there would reach the document, not the field.
        assert!(!focus_holds_pixel(PixelFocusEvidence {
            focused_covers_point: true,
            focused_within_hit: false,
            focused_is_text_input: false,
            focused_is_web_document: true,
            hit_reports_focus: false,
            hit_is_web_document: false,
        }));
    }

    #[test]
    fn a_focused_web_document_and_cached_web_area_hit_do_not_hold_the_point() {
        // Chromium (#9747): after blur(), AXFocusedUIElement is AXWebArea with
        // AXFocused=true, and CachingAsyncHitTest returns that same AXWebArea
        // for any point inside the viewport after flush_pending_web_updates
        // hit-tests empty page space. That must not short-circuit focusing.
        assert!(!focus_holds_pixel(PixelFocusEvidence {
            focused_covers_point: true,
            focused_within_hit: true,
            focused_is_text_input: false,
            focused_is_web_document: true,
            hit_reports_focus: true,
            hit_is_web_document: true,
        }));
        // Same if the hit-test stops at an ancestor of AXWebArea (e.g. AXScrollArea).
        assert!(!focus_holds_pixel(PixelFocusEvidence {
            focused_covers_point: true,
            focused_within_hit: true,
            focused_is_text_input: false,
            focused_is_web_document: true,
            hit_reports_focus: false,
            hit_is_web_document: false,
        }));
        // A coarse AXWebArea hit must not vouch for an enclosing non-text AXGroup either.
        assert!(!focus_holds_pixel(PixelFocusEvidence {
            focused_covers_point: true,
            focused_within_hit: true,
            focused_is_text_input: false,
            focused_is_web_document: false,
            hit_reports_focus: false,
            hit_is_web_document: true,
        }));
    }

    #[test]
    fn the_field_at_the_point_holds_it() {
        let field = PixelFocusEvidence {
            focused_covers_point: true,
            focused_within_hit: true,
            focused_is_text_input: true,
            focused_is_web_document: false,
            hit_reports_focus: false,
            hit_is_web_document: false,
        };
        assert!(focus_holds_pixel(field));
        // Chromium's omnibox: the hit-test returns an enclosing group.
        assert!(focus_holds_pixel(PixelFocusEvidence {
            focused_is_text_input: false,
            ..field
        }));
        // A text field whose hit-test returns one of its own text runs.
        assert!(focus_holds_pixel(PixelFocusEvidence {
            focused_within_hit: false,
            ..field
        }));
        // An already-focused web text input (e.g. right after Cmd+A) still
        // preserves its selection even if Chromium's cached hit-test returns AXWebArea.
        assert!(focus_holds_pixel(PixelFocusEvidence {
            hit_is_web_document: true,
            ..field
        }));
        // Background web content (Tauri): AXFocusedUIElement does not name
        // the DOM control, but the control reports AXFocused.
        assert!(focus_holds_pixel(PixelFocusEvidence {
            focused_covers_point: false,
            focused_within_hit: false,
            focused_is_text_input: false,
            focused_is_web_document: true,
            hit_reports_focus: true,
            hit_is_web_document: false,
        }));
    }

    #[test]
    fn focus_elsewhere_does_not_hold_the_point() {
        // WhatsApp: focus stayed on the transcript above the clicked composer.
        assert!(!focus_holds_pixel(PixelFocusEvidence {
            focused_covers_point: false,
            focused_within_hit: false,
            focused_is_text_input: true,
            focused_is_web_document: false,
            hit_reports_focus: false,
            hit_is_web_document: false,
        }));
    }

    #[test]
    fn element_focus_matches_requires_exact_target_and_window() {
        // Matching AXFocusedUIElement in the same window counts in both modes.
        for require_app_focus in [false, true] {
            assert!(element_focus_matches(ElementFocusEvidence {
                focused_in_other_window: false,
                focused_is_target_or_descendant: true,
                target_reports_focus: false,
                require_app_focus,
            }));
            // Focus on an enclosing AXWebArea or sibling never matches.
            assert!(!element_focus_matches(ElementFocusEvidence {
                focused_in_other_window: false,
                focused_is_target_or_descendant: false,
                target_reports_focus: false,
                require_app_focus,
            }));
            // Focus in a sibling window is rejected even if target reports AXFocused.
            assert!(!element_focus_matches(ElementFocusEvidence {
                focused_in_other_window: true,
                focused_is_target_or_descendant: false,
                target_reports_focus: true,
                require_app_focus,
            }));
        }
        // Background mode accepts target.AXFocused when AXFocusedUIElement omits
        // the DOM control (WebKit/Tauri); foreground mode requires AXFocusedUIElement.
        assert!(element_focus_matches(ElementFocusEvidence {
            focused_in_other_window: false,
            focused_is_target_or_descendant: false,
            target_reports_focus: true,
            require_app_focus: false,
        }));
        assert!(!element_focus_matches(ElementFocusEvidence {
            focused_in_other_window: false,
            focused_is_target_or_descendant: false,
            target_reports_focus: true,
            require_app_focus: true,
        }));
    }

    #[test]
    fn ax_focus_followup_escalates_in_foreground_and_stops_in_background() {
        assert_eq!(
            decide_ax_focus_followup(true, true),
            AxFocusFollowup::AwaitConfirmation {
                escalate_on_timeout: true,
            }
        );
        assert_eq!(
            decide_ax_focus_followup(true, false),
            AxFocusFollowup::AwaitConfirmation {
                escalate_on_timeout: false,
            }
        );
        assert_eq!(
            decide_ax_focus_followup(false, true),
            AxFocusFollowup::ClickNow
        );
        assert_eq!(
            decide_ax_focus_followup(false, false),
            AxFocusFollowup::DoneBackground
        );
        assert!(!PixelFocusOutcome::AlreadyFocused.acted());
        assert!(PixelFocusOutcome::FocusedAx.acted());
        assert!(PixelFocusOutcome::Clicked.acted());
    }

    #[test]
    fn confirms_a_point_inside_the_focused_element() {
        let composer = [100.0, 800.0, 250.0, 24.0];
        assert!(point_within_rect(composer, 220.0, 812.0));
        assert!(
            point_within_rect(composer, 100.0, 800.0),
            "top-left is inside"
        );
    }

    #[test]
    fn rejects_a_point_outside_the_focused_element() {
        // The WhatsApp case: the click targeted the composer but focus stayed on
        // the transcript above it, so the clicked point is not inside the
        // focused element's rect and the caller must escalate.
        let transcript = [100.0, 100.0, 640.0, 690.0];
        assert!(!point_within_rect(transcript, 220.0, 812.0));
    }

    #[test]
    fn excludes_the_far_edges() {
        let rect = [0.0, 0.0, 10.0, 10.0];
        assert!(!point_within_rect(rect, 10.0, 5.0));
        assert!(!point_within_rect(rect, 5.0, 10.0));
    }

    #[test]
    fn a_degenerate_rect_never_confirms() {
        assert!(!point_within_rect([5.0, 5.0, 0.0, 0.0], 5.0, 5.0));
        assert!(!point_within_rect([5.0, 5.0, -3.0, 10.0], 5.0, 6.0));
    }
}

#[cfg(test)]
mod recording_start_guard_tests {
    use cua_driver_core::recording::{RecordingSession, StopBy};
    use cua_driver_core::session::fire_session_end;

    #[test]
    fn start_refuses_for_ended_session_owner() {
        // THE FIX (recording side): an in-flight start_recording owned by a
        // session that already ended would leak an ffmpeg/SCStream process owned
        // by a dead session that is never reaped. start() must refuse.
        let rec = RecordingSession::new();
        let sid = "wb-recording-ended-W4X5Y6";
        fire_session_end(sid);
        assert!(cua_driver_core::session::is_session_ended(sid));

        let dir = std::env::temp_dir().join("wb-rec-ended");
        let err = rec.start(dir.to_str().unwrap(), false, Some(sid));
        assert!(err.is_err(), "start for an ended session owner must error");
        assert!(
            !rec.current_state().enabled,
            "no recording may start for a dead session"
        );
    }

    #[test]
    fn start_succeeds_for_live_session_owner() {
        let rec = RecordingSession::new();
        let sid = "wb-recording-live-Z7A8B9";
        assert!(!cua_driver_core::session::is_session_ended(sid));
        let dir = std::env::temp_dir().join("wb-rec-live");
        // record_video=false avoids spawning ffmpeg in the test.
        let ok = rec.start(dir.to_str().unwrap(), false, Some(sid));
        assert!(ok.is_ok(), "start for a live session owner must succeed");
        assert!(rec.current_state().enabled);
        let _ = rec.stop(StopBy::Owner(sid));
    }

    #[test]
    fn start_succeeds_for_anonymous_owner() {
        // owner = None (CLI one-shot / legacy shim) is never gated.
        let rec = RecordingSession::new();
        let dir = std::env::temp_dir().join("wb-rec-anon");
        let ok = rec.start(dir.to_str().unwrap(), false, None);
        assert!(ok.is_ok(), "anonymous start must never be gated");
        assert!(rec.current_state().enabled);
        let _ = rec.stop(StopBy::Anyone);
    }
}

#[cfg(test)]
mod windowserver_refusal_tests {
    use super::*;

    #[test]
    fn refusal_names_the_reason_and_the_app_bundle_daemon() {
        let result = windowserver_connection_refusal(42, Some(7));
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured");
        assert_eq!(structured["code"], "background_unavailable");
        assert_eq!(structured["reason"], "windowserver_connection_invalid");
        assert_eq!(structured["status"], 1002);
        assert_eq!(structured["window_id"], 7);
        assert!(structured["hint"]
            .as_str()
            .unwrap()
            .contains("cua-driver permissions grant"));
    }
}

#[cfg(test)]
mod element_disabled_tests {
    use super::*;
    use crate::input::ax_actions::ElementDisabled;

    fn disabled() -> ElementDisabled {
        ElementDisabled {
            action: "set_value".into(),
        }
    }

    #[test]
    fn background_app_refusal_is_coded_and_escalates_to_foreground() {
        let result = disabled_refusal(42, 7, &disabled(), true);
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured");
        assert_eq!(structured["code"], "element_disabled");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["action"], "set_value");
        assert_eq!(structured["window_id"], 7);
        // run_steps' foreground_fallback keys off this field.
        assert_eq!(structured["escalation"]["recommended"], "foreground");
    }

    #[test]
    fn frontmost_app_refusal_does_not_suggest_fronting() {
        let result = disabled_refusal(42, 7, &disabled(), false);
        let structured = result.structured_content.expect("structured");
        assert_eq!(structured["code"], "element_disabled");
        assert!(structured.get("escalation").is_none(), "{structured}");
    }

    #[test]
    fn validate_on_screen_hint_requires_connected_and_matching_epochs() {
        let win = crate::windows::WindowDescription {
            window_id: 7,
            pid: 42,
            app_name: "Demo".into(),
            title: "Main".into(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            layer: 0,
            is_on_screen: true,
            alpha: 1.0,
        };
        let mut connected =
            crate::windows::OnScreenWindows::from_captured(vec![win.clone()], (3, 7));
        assert_eq!(
            validate_on_screen_hint(&mut connected, true, 3, 7).map(<[_]>::len),
            Some(1)
        );
        assert!(validate_on_screen_hint(&mut connected, true, 4, 7).is_none());

        let mut disconnected = crate::windows::OnScreenWindows::from_captured(vec![win], (3, 7));
        assert!(
            validate_on_screen_hint(&mut disconnected, false, 3, 7).is_none(),
            "disconnected desktop must clear and reject cached on_screen slice even with matching epochs"
        );
        assert!(disconnected.as_deref().is_none());
    }

    #[tokio::test]
    async fn gate_flights_enforces_hard_timeout_phase_busy_isolation_and_cancel_safety() {
        use super::{
            gate_run_error_stop, gate_run_error_to_refusal, run_gate_bounded_on,
            run_gate_bounded_until, GateFlights, GateRunError, WINDOWSERVER_BUSY,
        };
        use crate::ax::exact_target::{
            GATE_PHASE_AX, GATE_PHASE_SESSION_LOCK, GATE_PHASE_WINDOWSERVER,
        };
        use cua_driver_core::background_input::refusal_codes;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{mpsc, Arc};
        use std::time::Duration;

        let flights = Arc::new(GateFlights::new());

        // 1. Timeout in each phase expires the deadline and maps to the right refusal.
        for (phase_tag, saw_unresp, expected_code, expected_stop, expect_retryable) in [
            (
                GATE_PHASE_AX,
                false,
                refusal_codes::APP_UNRESPONSIVE,
                "hard_timeout_ax",
                false,
            ),
            (
                GATE_PHASE_WINDOWSERVER,
                false,
                WINDOWSERVER_BUSY,
                "hard_timeout_ws",
                true,
            ),
            (
                GATE_PHASE_SESSION_LOCK,
                false,
                WINDOWSERVER_BUSY,
                "hard_timeout_lock",
                true,
            ),
            (
                GATE_PHASE_SESSION_LOCK,
                true,
                refusal_codes::APP_UNRESPONSIVE,
                "hard_timeout_ax",
                false,
            ),
        ] {
            let pid = 1000 + i32::from(phase_tag) * 10 + i32::from(saw_unresp);
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let saw_cancel = Arc::new(AtomicBool::new(false));
            let saw_cancel_w = Arc::clone(&saw_cancel);
            let (done_tx, done_rx) = tokio::sync::oneshot::channel();

            let err = run_gate_bounded_until(
                &flights,
                pid,
                async move {
                    let _ = entered_rx.await;
                },
                move |cancel, phase, unresponsive| {
                    phase.store(phase_tag, Ordering::Release);
                    unresponsive.store(saw_unresp, Ordering::Release);
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    saw_cancel_w.store(cancel.load(Ordering::Acquire), Ordering::SeqCst);
                    let _ = done_tx.send(());
                    1u32
                },
            )
            .await
            .expect_err("blocked worker must time out");
            assert_eq!(gate_run_error_stop(err), expected_stop);
            let refusal = gate_run_error_to_refusal(pid, 77, err);
            let body = refusal.structured_content.expect("structured refusal");
            assert_eq!(body["code"], expected_code);
            assert_eq!(body["effect"], "refused");
            assert!(body.get("escalation").is_none());
            if expect_retryable {
                assert_eq!(body["retryable"], true);
            }

            // Concurrent second call for the same busy PID refuses immediately without spawning.
            let busy = run_gate_bounded_on(&flights, pid, Duration::from_secs(1), |_, _, _| {
                panic!("busy PID must not spawn a second worker");
            })
            .await
            .expect_err("busy PID must be rejected");
            assert!(matches!(busy, GateRunError::Busy { .. }));
            assert_eq!(gate_run_error_stop(busy), "slot_busy");

            // Different PID succeeds immediately while `pid` is wedged.
            let other =
                run_gate_bounded_on(&flights, pid + 1, Duration::from_secs(2), |_, _, _| 9u32)
                    .await
                    .expect("unrelated PID must stay unblocked");
            assert_eq!(other, 9);

            let _ = release_tx.send(());
            done_rx.await.expect("worker exits");
            assert!(saw_cancel.load(Ordering::SeqCst));
        }

        // 2. Dropping the future mid-await triggers `SingleFlightDeadline::expire()`.
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let saw_cancel = Arc::new(AtomicBool::new(false));
        let saw_cancel_w = Arc::clone(&saw_cancel);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let flights_c = Arc::clone(&flights);
        let task = tokio::spawn(async move {
            run_gate_bounded_on(
                &flights_c,
                2222,
                Duration::from_secs(30),
                move |cancel, _, _| {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    saw_cancel_w.store(cancel.load(Ordering::Acquire), Ordering::SeqCst);
                    let _ = done_tx.send(());
                },
            )
            .await
        });
        entered_rx.await.expect("worker started");
        task.abort();
        let _ = task.await;
        let _ = release_tx.send(());
        done_rx.await.expect("worker exits after drop");
        assert!(saw_cancel.load(Ordering::SeqCst));

        // 3. Idle eviction keeps slots bounded at GATE_FLIGHTS_MAX_IDLE (8).
        for p in 3000..3015 {
            assert_eq!(
                run_gate_bounded_on(&flights, p, Duration::from_secs(2), move |_, _, _| p)
                    .await
                    .unwrap(),
                p
            );
        }
        assert!(flights.inner.lock().unwrap().slots.len() <= super::GATE_FLIGHTS_MAX_IDLE);
    }

    #[test]
    fn lock_probe_timeout_and_live_fact_source_cancellation_fail_closed() {
        use super::{
            gate_retry_budget, lock_probe_timeout_refusal, BackgroundGateRefusal, LiveFactSource,
            PreGatheredAx, WINDOWSERVER_BUSY,
        };
        use cua_driver_core::background_input::{ExactWindowTarget, WindowServerOwnership};
        use cua_driver_core::background_retry::FactSource;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let refusal = BackgroundGateRefusal {
            target: ExactWindowTarget {
                pid: 42,
                window_id: 7,
            },
            refusal: lock_probe_timeout_refusal(),
            facts: super::empty_fail_closed_facts(false),
            gathers: 1,
            ax_ms: 0,
            lock_ms: 1000,
            stop: Some("hard_timeout_lock"),
        };
        assert_eq!(refusal.refusal.advice, None);
        let result: cua_driver_core::protocol::ToolResult = refusal.into();
        let body = result.structured_content.expect("structured refusal");
        assert_eq!(body["code"], WINDOWSERVER_BUSY);
        assert_eq!(body["retryable"], true);
        assert!(body.get("escalation").is_none());

        // LiveFactSource sets deadline = started + 5_000 ms, preserves it from `PreGatheredAx`,
        // and aborts `gather` and `pause` immediately when `cancel` is set.
        let earlier = Instant::now() - Duration::from_secs(2);
        let cancel = Arc::new(AtomicBool::new(true));
        let pre = PreGatheredAx {
            ax: crate::ax::exact_target::AxBackgroundFacts {
                ax_window_present: true,
                target_minimized: Some(false),
                app_hidden: Some(false),
                competing_keyboard_destinations: 0,
                element: cua_driver_core::background_input::ElementAncestry::NotAddressed,
                screen_locked: false,
                locked_on_screen_siblings: None,
                app_unresponsive: false,
            },
            focused_window: None,
            count_competing_keyboard: false,
            connected: true,
            epoch: 1,
            windows_epoch: 1,
            started: earlier,
            ipc_stop: None,
            lock_probe_timed_out: false,
            ax_ms: 5,
            lock_ms: 1,
        };
        let mut source = LiveFactSource::new(42, 7, None)
            .with_initial_ax(Some(pre))
            .with_bounds(Some(Arc::clone(&cancel)), None, None, None, None);
        assert_eq!(source.deadline, earlier + gate_retry_budget());
        let facts = source.gather();
        assert!(!facts.ax_window_present);
        assert_eq!(facts.window_server, WindowServerOwnership::NotFound);

        let before_pause = Instant::now();
        source.pause(Duration::from_secs(5));
        assert!(before_pause.elapsed() < Duration::from_secs(1));
        assert!(cancel.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn gate_flights_waits_for_cancelled_or_panicking_worker_and_fails_fast_when_stalled() {
        use super::{
            run_gate_bounded_cancellable_on, run_gate_bounded_on, run_gate_bounded_until,
            GateFlights, GateRunError,
        };
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{mpsc, Arc};
        use std::time::{Duration, Instant};

        let flights = Arc::new(GateFlights::new());

        // 1. Aborting/cancelling a worker sets its shared cancel flag synchronously
        //    and does NOT mark the slot stalled; an immediate follow-up call on the
        //    same PID waits on `Notify` and succeeds once the worker drains.
        let pid = 4101;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let flights_a = Arc::clone(&flights);
        let cancel_a = Arc::clone(&cancel);
        let task = tokio::spawn(async move {
            run_gate_bounded_cancellable_on(
                &flights_a,
                pid,
                Duration::from_secs(30),
                cancel_a,
                move |c, _, _| {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    assert!(c.load(Ordering::Acquire));
                },
            )
            .await
        });
        entered_rx.await.expect("worker entered");
        cancel.store(true, Ordering::Release);
        task.abort();

        let flights_b = Arc::clone(&flights);
        let waiter = tokio::spawn(async move {
            run_gate_bounded_on(&flights_b, pid, Duration::from_secs(2), |_, _, _| 77u32).await
        });
        tokio::task::yield_now().await;
        let _ = release_tx.send(());
        let _ = task.await;
        assert_eq!(waiter.await.unwrap(), Ok(77));

        // 2. When the draining worker panics, reverse drop order releases `permit`
        //    before notifying waiters, so the waiting caller acquires and succeeds.
        let pid_panic = 4102;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let flights_p = Arc::clone(&flights);
        let p_task = tokio::spawn(async move {
            run_gate_bounded_on(
                &flights_p,
                pid_panic,
                Duration::from_secs(30),
                move |_, _, _| {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    panic!("simulated worker panic");
                },
            )
            .await
        });
        entered_rx.await.expect("panic worker entered");
        let flights_w = Arc::clone(&flights);
        let w_task = tokio::spawn(async move {
            run_gate_bounded_on(&flights_w, pid_panic, Duration::from_secs(2), |_, _, _| {
                88u32
            })
            .await
        });
        tokio::task::yield_now().await;
        let _ = release_tx.send(());
        assert_eq!(p_task.await.unwrap(), Err(GateRunError::Panicked));
        assert_eq!(w_task.await.unwrap(), Ok(88));

        // 3. A waiter waiting on a healthy worker wakes and fails fast the instant
        //    that holder's hard deadline fires (marking the slot stalled), and a
        //    subsequent caller also fails fast without waiting.
        let pid_stall = 4103;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (stall_tx, stall_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let flights_h = Arc::clone(&flights);
        let holder = tokio::spawn(async move {
            run_gate_bounded_until(
                &flights_h,
                pid_stall,
                async move {
                    let _ = stall_rx.await;
                },
                move |_, _, _| {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    let _ = done_tx.send(());
                },
            )
            .await
        });
        entered_rx.await.expect("holder entered");

        let flights_w = Arc::clone(&flights);
        let w_started = Instant::now();
        let waiter = tokio::spawn(async move {
            run_gate_bounded_on(&flights_w, pid_stall, Duration::from_secs(5), |_, _, _| {
                1u32
            })
            .await
        });
        tokio::task::yield_now().await;
        let _ = stall_tx.send(());
        assert!(matches!(
            holder.await.unwrap(),
            Err(GateRunError::TimedOut { .. })
        ));
        assert!(matches!(
            waiter.await.unwrap(),
            Err(GateRunError::Busy { .. })
        ));
        assert!(w_started.elapsed() < Duration::from_secs(1));

        let ff_started = Instant::now();
        let ff = run_gate_bounded_on(&flights, pid_stall, Duration::from_secs(5), |_, _, _| {
            panic!("stalled slot must not spawn");
        })
        .await;
        assert!(matches!(ff, Err(GateRunError::Busy { .. })));
        assert!(ff_started.elapsed() < Duration::from_secs(1));

        let _ = release_tx.send(());
        done_rx.await.expect("holder exits");

        // 4. Pre-cancelled `run_gate_bounded_cancellable_on` never acquires or runs.
        let pre_cancel = Arc::new(AtomicBool::new(true));
        let res = run_gate_bounded_cancellable_on(
            &flights,
            4104,
            Duration::from_secs(2),
            pre_cancel,
            |_, _, _| panic!("pre-cancelled worker must not execute"),
        )
        .await;
        assert!(matches!(res, Err(GateRunError::TimedOut { .. })));
    }

    #[test]
    fn cooperative_ax_timeout_refuses_fail_closed_without_foreground_or_hard_timeout_lock() {
        use super::{
            decide_background_window_with_bounds, decide_bounded_background_facts, gate_stop_label,
            PreGatheredAx, WINDOWSERVER_BUSY,
        };
        use crate::ax::exact_target::AxBackgroundFacts;
        use crate::ax::responsiveness::AxIpcStop;
        use crate::windows::{WindowBounds, WindowDescription};
        use cua_driver_core::background_input::{
            refusal_codes, BackgroundAction, BackgroundInputDecision, BackgroundTargetFacts,
            ElementAncestry, ExactWindowTarget, WindowServerOwnership,
        };
        use std::time::{Duration, Instant};

        let make_desc = || WindowDescription {
            window_id: 77,
            pid: 42,
            app_name: "App".into(),
            title: "Main".into(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            layer: 0,
            is_on_screen: true,
            alpha: 1.0,
        };
        let target = ExactWindowTarget {
            pid: 42,
            window_id: 77,
        };

        // Branch A (nonzero remaining budget, lock probe returned `Some(false)`)
        // and Branch B (zero remaining budget, lock probe skipped with `lock_ms = 0`):
        for (label, lock_ms, age_ms) in [
            ("nonzero_budget_unlocked", 12u64, 4_920u64),
            ("zero_budget_skipped", 0u64, 5_000u64),
        ] {
            let pre = PreGatheredAx {
                ax: AxBackgroundFacts {
                    ax_window_present: false,
                    target_minimized: None,
                    app_hidden: None,
                    competing_keyboard_destinations: 0,
                    element: ElementAncestry::NotAddressed,
                    screen_locked: false,
                    locked_on_screen_siblings: None,
                    app_unresponsive: false,
                },
                focused_window: None,
                count_competing_keyboard: false,
                connected: true,
                epoch: 1,
                windows_epoch: 1,
                started: Instant::now() - Duration::from_millis(age_ms),
                ipc_stop: Some(AxIpcStop::Timeout),
                lock_probe_timed_out: false,
                ax_ms: 4_900,
                lock_ms,
            };
            let refused = decide_background_window_with_bounds(
                42,
                77,
                None,
                BackgroundAction::WindowPointer,
                false,
                Some(make_desc()),
                Some(pre),
                false,
                None,
                None,
                None,
                None,
            )
            .err()
            .expect("cooperative AX timeout must refuse fail-closed");
            assert_eq!(refused.gathers, 1, "{label}");
            assert_eq!(refused.stop, Some("ax_timeout"), "{label}");
            assert_eq!(refused.refusal.advice, None, "{label}");
            assert_eq!(
                refused.refusal.code,
                refusal_codes::APP_UNRESPONSIVE,
                "{label}"
            );
            assert_ne!(
                refused.refusal.code,
                refusal_codes::OFF_SPACE_OR_AX_UNRESOLVED,
                "{label}"
            );
            assert!(!refused.refusal.reason.contains("  "), "{label}");
        }

        // Element-addressed `Unproven` under `ipc_timed_out` skips `check_menu_open`
        // and refuses with `advice: None` (never `element_outside_target_window`).
        let facts = BackgroundTargetFacts {
            window_server: WindowServerOwnership::SamePid,
            ax_window_present: false,
            target_minimized: None,
            app_hidden: None,
            competing_keyboard_destinations: 0,
            element: ElementAncestry::Unproven,
            screen_locked: false,
            locked_on_screen_siblings: None,
            app_unresponsive: false,
        };
        let decision = decide_bounded_background_facts(
            target,
            &facts,
            BackgroundAction::AxSemantic,
            false,
            false,
            true,
            false,
            || panic!("menu lookup must be skipped on cooperative AX timeout"),
        );
        match decision {
            BackgroundInputDecision::Refuse(refusal) => {
                assert_eq!(refusal.code, refusal_codes::APP_UNRESPONSIVE);
                assert_eq!(refusal.advice, None);
            }
            BackgroundInputDecision::Execute { .. } => panic!("must refuse"),
        }
        assert_eq!(
            gate_stop_label(&facts, false, Some(AxIpcStop::Timeout)),
            Some("ax_timeout")
        );

        // When lock probe returned `Some(true)`, `screen_locked` stays ahead of `ax_timeout`.
        let locked_facts = BackgroundTargetFacts {
            screen_locked: true,
            ..facts.clone()
        };
        let decision = decide_bounded_background_facts(
            target,
            &locked_facts,
            BackgroundAction::WindowPointer,
            false,
            false,
            true,
            false,
            || panic!("menu lookup must be skipped when screen is locked"),
        );
        match decision {
            BackgroundInputDecision::Refuse(refusal) => {
                assert_eq!(refusal.code, refusal_codes::SCREEN_LOCKED);
                assert_eq!(refusal.advice, None);
            }
            BackgroundInputDecision::Execute { .. } => panic!("must refuse"),
        }
        assert_eq!(
            gate_stop_label(&locked_facts, false, Some(AxIpcStop::Timeout)),
            None
        );

        // Actually attempted & timed-out lock probe still emits `windowserver_busy` / `hard_timeout_lock`.
        let decision = decide_bounded_background_facts(
            target,
            &facts,
            BackgroundAction::WindowPointer,
            false,
            true,
            false,
            false,
            || panic!("menu lookup must be skipped on lock probe timeout"),
        );
        match decision {
            BackgroundInputDecision::Refuse(refusal) => {
                assert_eq!(refusal.code, WINDOWSERVER_BUSY);
                assert_eq!(refusal.advice, None);
            }
            BackgroundInputDecision::Execute { .. } => panic!("must refuse"),
        }
        assert_eq!(
            gate_stop_label(&facts, true, None),
            Some("hard_timeout_lock")
        );
    }

    #[tokio::test]
    async fn refusal_strings_have_no_double_spaces_and_zero_budget_preserves_pre_telemetry() {
        use super::{
            ax_timeout_refusal, gate_background_window_inner, gate_run_error_to_refusal,
            lock_probe_timeout_refusal, GateRunError, GateTelemetry, PreGatheredAx,
            GATE_HARD_DEADLINE,
        };
        use crate::ax::exact_target::{
            AxBackgroundFacts, GATE_PHASE_AX, GATE_PHASE_SESSION_LOCK, GATE_PHASE_WINDOWSERVER,
        };
        use crate::ax::responsiveness::AxIpcStop;
        use cua_driver_core::background_input::{BackgroundAction, ElementAncestry};
        use std::time::{Duration, Instant};

        for err in [
            GateRunError::Busy {
                phase: GATE_PHASE_AX,
                saw_unresponsive: false,
            },
            GateRunError::Busy {
                phase: GATE_PHASE_SESSION_LOCK,
                saw_unresponsive: false,
            },
            GateRunError::Busy {
                phase: GATE_PHASE_WINDOWSERVER,
                saw_unresponsive: false,
            },
            GateRunError::TimedOut {
                phase: GATE_PHASE_AX,
                saw_unresponsive: false,
            },
            GateRunError::TimedOut {
                phase: GATE_PHASE_SESSION_LOCK,
                saw_unresponsive: false,
            },
            GateRunError::TimedOut {
                phase: GATE_PHASE_WINDOWSERVER,
                saw_unresponsive: false,
            },
            GateRunError::Panicked,
        ] {
            let res = gate_run_error_to_refusal(42, 7, err);
            let reason = res.structured_content.as_ref().unwrap()["reason"]
                .as_str()
                .unwrap();
            assert!(!reason.contains("  "), "double space in: {reason:?}");
        }
        assert!(!lock_probe_timeout_refusal().reason.contains("  "));
        assert!(!ax_timeout_refusal(42, 7).reason.contains("  "));

        // Zero remaining hard budget preserves `pre`'s gathers/ax_ms/lock_ms and phase.
        let expired = Instant::now() - GATE_HARD_DEADLINE - Duration::from_millis(50);
        for (unresp, lock_to, ipc_stop, expected_stop) in [
            (
                true,
                false,
                Some(AxIpcStop::AppUnresponsive),
                "hard_timeout_ax",
            ),
            (false, true, None, "hard_timeout_lock"),
            (false, false, Some(AxIpcStop::Timeout), "hard_timeout_ax"),
            (false, false, None, "hard_timeout_ws"),
        ] {
            let pre = PreGatheredAx {
                ax: AxBackgroundFacts {
                    ax_window_present: false,
                    target_minimized: None,
                    app_hidden: None,
                    competing_keyboard_destinations: 0,
                    element: ElementAncestry::NotAddressed,
                    screen_locked: false,
                    locked_on_screen_siblings: None,
                    app_unresponsive: unresp,
                },
                focused_window: None,
                count_competing_keyboard: false,
                connected: true,
                epoch: 1,
                windows_epoch: 1,
                started: expired,
                ipc_stop,
                lock_probe_timed_out: lock_to,
                ax_ms: 123,
                lock_ms: 45,
            };
            let mut telemetry = GateTelemetry::default();
            let err = gate_background_window_inner(
                42,
                7,
                None,
                BackgroundAction::WindowPointer,
                false,
                None,
                Some(pre),
                false,
                Some(expired),
                Some(&mut telemetry),
            )
            .await
            .err()
            .expect("expired hard budget must return refusal");
            assert_eq!(err.is_error, Some(true));
            assert_eq!(telemetry.gathers, 1);
            assert_eq!(telemetry.ax_ms, Some(123));
            assert_eq!(telemetry.lock_ms, Some(45));
            assert_eq!(telemetry.stop, Some(expected_stop));
        }

        // Expired `budget_anchor` with `initial_ax = None` also refuses immediately.
        let mut telemetry = GateTelemetry::default();
        let err = gate_background_window_inner(
            42,
            7,
            None,
            BackgroundAction::WindowPointer,
            false,
            None,
            None,
            false,
            Some(expired),
            Some(&mut telemetry),
        )
        .await
        .err()
        .expect("expired anchor without initial_ax must return refusal");
        assert_eq!(err.is_error, Some(true));
        assert_eq!(telemetry.gathers, 0);
        assert_eq!(telemetry.stop, Some("hard_timeout_ws"));
    }

    #[test]
    fn live_fact_source_preserves_last_window_from_cache_when_consuming_initial_ax() {
        use super::{LiveFactSource, PreGatheredAx};
        use crate::ax::exact_target::AxBackgroundFacts;
        use crate::windows::{WindowBounds, WindowDescription};
        use cua_driver_core::background_input::ElementAncestry;
        use cua_driver_core::background_retry::FactSource;
        use std::time::Instant;

        let make_desc = || WindowDescription {
            window_id: 7,
            pid: 42,
            app_name: "App".into(),
            title: "Main".into(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            layer: 0,
            is_on_screen: true,
            alpha: 1.0,
        };
        let make_pre = || PreGatheredAx {
            ax: AxBackgroundFacts {
                ax_window_present: true,
                target_minimized: None,
                app_hidden: Some(false),
                competing_keyboard_destinations: 0,
                element: ElementAncestry::NotAddressed,
                screen_locked: false,
                locked_on_screen_siblings: None,
                app_unresponsive: false,
            },
            focused_window: None,
            count_competing_keyboard: false,
            connected: true,
            epoch: 1,
            windows_epoch: 1,
            started: Instant::now(),
            ipc_stop: None,
            lock_probe_timed_out: false,
            ax_ms: 1,
            lock_ms: 0,
        };
        for allow_cached in [true, false] {
            let mut source = LiveFactSource::new(42, 7, None)
                .with_initial_window(Some(make_desc()))
                .with_initial_ax(Some(make_pre()))
                .with_allow_cached_window(allow_cached);
            let _ = source.gather();
            assert_eq!(source.last_window_from_cache, allow_cached);
        }
    }
}

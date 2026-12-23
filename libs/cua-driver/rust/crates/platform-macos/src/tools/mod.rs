// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! MCP tool implementations for macOS.

mod agent_display;
mod bring_to_front;
mod calc_cell;
mod capture_binding;
mod check_permissions;
mod click;
mod clipboard;
mod cursor_tools;
pub(crate) mod desktop_pointer_guard;
mod double_click;
mod drag;
mod get_config;
mod get_cursor_position;
mod get_desktop_state;
pub(crate) mod get_screen_size;
mod get_window_state;
pub(crate) mod health_report;
mod hotkey;
mod invoke_menu;
mod kill_app;
mod launch_app;
mod list_apps;
mod list_windows;
mod menu_equivalent;
mod menu_raise;
mod move_cursor;
mod page;
mod pixel_route;
mod press_key;
pub(crate) mod px_frame;
mod right_click;
mod scroll;
mod set_config;
mod set_value;
pub(crate) mod set_window_frame;
mod type_text;
mod zoom;

use cua_driver_core::{
    tool::{Tool, ToolRegistry},
    window_target::{PidOnlyWindowTargetGuard, WindowTargetCandidate, WindowTargetCandidates},
};
use std::collections::HashMap;
use std::sync::Arc;

use crate::{ax::snapshot::Snapshots, cursor::state::CursorRegistry};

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
}

fn pid_window_target_candidates(pid: i64) -> Vec<WindowTargetCandidate> {
    let Ok(pid) = i32::try_from(pid) else {
        return Vec::new();
    };
    let enumeration = crate::windows::all_windows_with_space_snapshot();
    let mut windows = enumeration.windows;
    windows.retain(|window| window.pid == pid);
    crate::windows::retain_ax_reachable(&mut windows, enumeration.current_space_id);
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
pub(crate) use check_permissions::driver_daemon_direct_capture_evidence_store;
pub use cua_driver_core::snapshot_store::ZoomContext;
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

/// Exclusive per-process ownership of one background mutation. Callers must
/// keep this value alive through actuator dispatch, focus restoration, and
/// target-bound verification.
/// The window a pid-only call means: the app's focused window, else its
/// frontmost on-screen window. Fills `window_id` for tools that need one
/// when the caller named only the app's pid.
pub(crate) fn default_window_for_pid(args: &mut serde_json::Value) {
    let Some(object) = args.as_object_mut() else {
        return;
    };
    if object
        .get("window_id")
        .is_some_and(|value| !value.is_null())
    {
        return;
    }
    let Some(pid) = object
        .get("pid")
        .and_then(serde_json::Value::as_i64)
        .and_then(|pid| i32::try_from(pid).ok())
    else {
        return;
    };
    let focused = crate::ax::bindings::focused_window_id_of_pid(pid).map(|window| window.root);
    let window_id = focused.or_else(|| {
        crate::windows::all_windows()
            .into_iter()
            .filter(|window| window.pid == pid && window.is_on_screen && window.layer == 0)
            .filter(|window| window.bounds.width >= 2.0 && window.bounds.height >= 2.0)
            .max_by_key(|window| window.z_index)
            .map(|window| window.window_id)
    });
    if let Some(window_id) = window_id {
        object.insert("window_id".into(), serde_json::json!(window_id));
    }
}

pub(crate) struct BackgroundMutationLease {
    pid: i32,
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

impl BackgroundMutationLease {
    /// Revalidate another actuator class while retaining the same per-PID
    /// lease. This supports explicit ladders without deadlocking by attempting
    /// to reacquire the coordinator recursively.
    pub(crate) async fn gate_again(
        &self,
        window_id: u32,
        element_ptr: Option<usize>,
        action: cua_driver_core::background_input::BackgroundAction,
    ) -> Result<(), cua_driver_core::protocol::ToolResult> {
        decide_background_window_action(self.pid, window_id, element_ptr, action, false)
            .await
            .map(|_| ())
    }
}

/// Decides one background action; `Ok(true)` when it runs under a lock because
/// the caller passed `locked_input`.
async fn decide_background_window_action(
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
    action: cua_driver_core::background_input::BackgroundAction,
    locked_input: bool,
) -> Result<bool, cua_driver_core::protocol::ToolResult> {
    let element_guard =
        element_ptr.map(|ptr| unsafe { crate::ax::snapshot::RetainedElement::retain(ptr) });
    tokio::task::spawn_blocking(move || {
        decide_background_window_action_blocking(
            pid,
            window_id,
            element_guard.as_ref().map(|guard| guard.as_ptr()),
            action,
            locked_input,
        )
    })
    .await
    .map_err(|error| {
        cua_driver_core::protocol::ToolResult::error(format!(
            "Could not gather exact-target facts for pid {pid} window {window_id}: {error}"
        ))
    })?
}

/// The caller holds the mutation lease and retains any addressed element.
fn decide_background_window_action_blocking(
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
    action: cua_driver_core::background_input::BackgroundAction,
    locked_input: bool,
) -> Result<bool, cua_driver_core::protocol::ToolResult> {
    use cua_driver_core::background_input::{
        decide_background_input_under_lock, BackgroundInputDecision, ElementAncestry,
        ExactWindowTarget,
    };
    let target = ExactWindowTarget { pid, window_id };
    let mut source = LiveFactSource::new(pid, window_id, element_ptr);
    let (facts, decision, _) = cua_driver_core::background_retry::decide_with_retry(
        &mut source,
        cua_driver_core::background_retry::RetryPolicy::DEFAULT,
        |facts| {
            if locked_input && facts.screen_locked {
                return decide_background_input_under_lock(target, facts, action);
            }
            // An unproven item of a Catalyst-style menu: is a menu of the
            // app still on screen (so a refusal does not leave it open
            // silently)?
            // A blocked app answers none of these reads; each would wait out
            // the messaging timeout, so skip them while it is blocked.
            let menu_open = facts.element == ElementAncestry::Unproven
                && !facts.app_unresponsive
                && element_ptr.is_some_and(|ptr| unsafe {
                    crate::ax::exact_target::in_parentless_menu(
                        ptr as crate::ax::bindings::AXUIElementRef,
                    )
                })
                && crate::windows::menu_window_ids(pid).is_some_and(|ids| !ids.is_empty());
            decide_with_open_menu(target, facts, action, menu_open)
        },
    );
    let under_lock = locked_input && facts.screen_locked;
    match decision {
        BackgroundInputDecision::Execute { .. } => Ok(under_lock),
        BackgroundInputDecision::Refuse(refusal) => {
            Err(background_refusal_result(pid, window_id, &refusal))
        }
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
    started: std::time::Instant,
}

impl LiveFactSource {
    pub(crate) fn new(pid: i32, window_id: u32, element_ptr: Option<usize>) -> Self {
        Self {
            pid,
            window_id,
            element_ptr,
            started: std::time::Instant::now(),
        }
    }
}

impl cua_driver_core::background_retry::FactSource for LiveFactSource {
    fn gather(&mut self) -> cua_driver_core::background_input::BackgroundTargetFacts {
        crate::ax::exact_target::gather_background_facts(self.pid, self.window_id, self.element_ptr)
    }
    fn elapsed(&mut self) -> std::time::Duration {
        self.started.elapsed()
    }
    fn pause(&mut self, duration: std::time::Duration) {
        std::thread::sleep(duration);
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
pub(crate) fn key_scope(
    pid: i32,
    window_id: Option<u32>,
) -> Result<Option<crate::input::skylight::WindowKeyScope>, String> {
    match window_id {
        Some(wid) if crate::input::skylight::is_focus_without_raise_available() => {
            // GTK 3 on Quartz routes keys through the window of the event
            // only while `NSApp` is active, so its app is told it is active
            // (without being raised) before its window is made key.
            let activation = (crate::input::pointer_toolkit::detect(pid)
                == Some(crate::input::pointer_toolkit::PointerReadingToolkit::GdkQuartz))
            .then(|| crate::input::appkit_activation::ActivationLease::acquire(pid, wid))
            .transpose()?;
            let mut scope =
                crate::input::skylight::enter_exact_window_key(pid as libc::pid_t, wid)?;
            if let Some(lease) = activation {
                scope.hold_activation(lease);
            }
            Ok(Some(scope))
        }
        _ => Ok(None),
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
    let Some(wid) = window_id.filter(|_| !foreground) else {
        return Ok(None);
    };
    match tokio::task::spawn_blocking(move || key_scope_or_refusal(pid, wid)).await {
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
    match key_scope(pid, Some(wid)) {
        Ok(scope) => Ok(scope),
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
pub(crate) async fn refuse_point_under_own_popup(
    pid: i32,
    window_id: u32,
    x: f64,
    y: f64,
) -> Result<(), cua_driver_core::protocol::ToolResult> {
    let cover = tokio::task::spawn_blocking(move || {
        crate::windows::same_app_surface_over(pid, window_id, x, y)
    })
    .await
    .ok()
    .flatten();
    let Some(cover) = cover else {
        return Ok(());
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

/// Acquire the per-PID mutation coordinator, gather fresh exact-target facts,
/// and ask the pure core for one background decision. `element_ptr` must stay
/// retained by the caller until the returned lease is dropped.
pub(crate) async fn gate_background_window_action(
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
    action: cua_driver_core::background_input::BackgroundAction,
) -> Result<BackgroundMutationLease, cua_driver_core::protocol::ToolResult> {
    let lease = acquire_background_mutation(pid).await;
    lease.gate_again(window_id, element_ptr, action).await?;
    Ok(lease)
}

/// [`gate_background_window_action`] for pid-routed keys. With `locked_input`
/// a locked session lets them through; the returned flag says it was locked,
/// so the caller skips the key-window records the lock leaves unconfirmable.
pub(crate) async fn gate_background_keys(
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
    action: cua_driver_core::background_input::BackgroundAction,
    locked_input: bool,
) -> Result<(BackgroundMutationLease, bool), cua_driver_core::protocol::ToolResult> {
    let lease = acquire_background_mutation(pid).await;
    let under_lock =
        decide_background_window_action(pid, window_id, element_ptr, action, locked_input).await?;
    Ok((lease, under_lock))
}

/// Schema of the `locked_input` argument of the keyboard tools.
pub(crate) fn locked_input_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "boolean",
        "description": "Send the keys even while the screen is locked, when window_id is its app's only on-screen window and neither an element nor x,y is addressed. The lock hides the window from accessibility, so the keys go unverified. Default false: a locked screen refuses."
    })
}

/// Under `locked_input`: the session is still locked and `window_id` is still
/// its pid's sole on-screen window, as the gate found it. Checked before every
/// key goes out, since a window can open or the Mac unlock mid-call.
pub(crate) fn locked_keys_may_send(pid: i32, window_id: u32) -> bool {
    crate::session::screen_locked()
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

pub(crate) async fn acquire_background_mutation(pid: i32) -> BackgroundMutationLease {
    BackgroundMutationLease {
        pid,
        _guard: crate::background_mutation::acquire(pid).await,
    }
}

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

/// px-focus for the keyboard family (type_text / press_key / hotkey): focus the
/// element at (x,y) before a keystroke — the *element px action* form of a
/// keyboard tool. When the exact window's focused element already covers the
/// point, nothing is clicked, so a Cmd+A selection survives a follow-up
/// type_text or Cmd+V. Otherwise prefer non-destructive AX focus; the
/// foreground rung falls back to a real pixel click when needed.
/// Reuses ClickTool's exact coordinate translation and delivery mode.
/// `Ok(false)` when the point's element already held the focus, `Ok(true)` when a focus action ran; `Err(ToolResult)` short-circuits the caller.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn focus_by_pixel(
    state: &Arc<ToolState>,
    pid: i32,
    window_id: Option<u32>,
    x: f64,
    y: f64,
    foreground: bool,
    session: Option<String>,
    session_id: Option<String>,
    from_zoom: bool,
    native_pixels: bool,
    mutation_lease: Option<&BackgroundMutationLease>,
) -> Result<bool, cua_driver_core::protocol::ToolResult> {
    focus_target_with_pixel(
        state,
        pid,
        window_id,
        x,
        y,
        foreground,
        session,
        session_id,
        from_zoom,
        native_pixels,
        mutation_lease,
        None,
    )
    .await
    .map(PixelFocusOutcome::acted)
}

/// Like [`focus_by_pixel`] when the caller already holds the resolved web
/// `AXUIElement` (from `element_token`) alongside its native-window-pixel
/// center. Checks and writes `AXFocused` directly on `target` instead of
/// round-tripping through `AXUIElementCopyElementAtPosition`, which Chromium's
/// `CachingAsyncHitTest` can satisfy with a cached `AXWebArea` spanning the
/// entire viewport after `flush_pending_web_updates` hit-tests empty page
/// space (#9747). Falls back to a real foreground click at `(x, y)` only when
/// `foreground` is true and direct AX focus is rejected or does not land on
/// `target`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn focus_element_with_pixel_fallback(
    state: &Arc<ToolState>,
    pid: i32,
    window_id: Option<u32>,
    target: &crate::ax::snapshot::RetainedElement,
    x: f64,
    y: f64,
    foreground: bool,
    session: Option<String>,
    session_id: Option<String>,
    from_zoom: bool,
    native_pixels: bool,
    mutation_lease: Option<&BackgroundMutationLease>,
) -> Result<PixelFocusOutcome, cua_driver_core::protocol::ToolResult> {
    focus_target_with_pixel(
        state,
        pid,
        window_id,
        x,
        y,
        foreground,
        session,
        session_id,
        from_zoom,
        native_pixels,
        mutation_lease,
        Some(target),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn focus_target_with_pixel(
    state: &Arc<ToolState>,
    pid: i32,
    window_id: Option<u32>,
    x: f64,
    y: f64,
    foreground: bool,
    session: Option<String>,
    session_id: Option<String>,
    from_zoom: bool,
    native_pixels: bool,
    mutation_lease: Option<&BackgroundMutationLease>,
    target: Option<&crate::ax::snapshot::RetainedElement>,
) -> Result<PixelFocusOutcome, cua_driver_core::protocol::ToolResult> {
    use cua_driver_core::tool::Tool;
    let mut click_args = focus_click_args(pid, x, y, "background", "focus", native_pixels);
    if let Some(wid) = window_id {
        click_args["window_id"] = serde_json::json!(wid);
        if let Some(lease) = mutation_lease {
            let (gate_element, gate_action) = match target {
                Some(element) => (
                    Some(element.as_ptr()),
                    cua_driver_core::background_input::BackgroundAction::AxSemantic,
                ),
                None => (
                    None,
                    cua_driver_core::background_input::BackgroundAction::WindowPointer,
                ),
            };
            lease.gate_again(wid, gate_element, gate_action).await?;
        }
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
        return Ok(PixelFocusOutcome::AlreadyFocused);
    }

    if let Some(element) = target {
        // Suppress any reflexive self-activation during the background AX focus
        // write so a subsequent foreground activation still records the true
        // prior frontmost app and restores it afterward (matching
        // `ClickTool`'s background hit-test focus rung).
        let prior_front = crate::apps::frontmost_pid();
        let write_target = element.clone();
        let ax_written = crate::focus_guard::with_focus_suppressed(
            Some(pid),
            prior_front,
            "focus_by_pixel.AXFocused",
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
    } else {
        if let Some(ref s) = session {
            click_args["session"] = serde_json::json!(s);
        }
        if let Some(ref s) = session_id {
            click_args["_session_id"] = serde_json::json!(s);
        }
        if from_zoom {
            click_args["from_zoom"] = serde_json::json!(true);
        }
        let click_tool = click::ClickTool::new(state.clone());
        let click = click_tool.invoke(click_args);
        let focus = if let Some(lease) = mutation_lease {
            crate::background_mutation::with_held_lease(lease.pid, click).await
        } else {
            click.await
        };
        if focus.is_error != Some(true) {
            // AXFocused is non-destructive: unlike a second real click, it keeps a
            // Cmd+A selection intact before a follow-up type_text or Cmd+V.
            // A background focus-click is `effect:"unverifiable"` by construction:
            // it cannot prove the renderer moved its first responder. Returning on
            // "it didn't error" therefore skipped the real-click fallback below
            // whenever the click was a silent no-op — advancing on transport
            // success alone, which is exactly what the ladder forbids. Confirm the
            // focus actually moved before claiming this rung worked.
            if await_pixel_focus(pid, window_id, x, y).await || !foreground {
                return Ok(PixelFocusOutcome::FocusedAx);
            }
        } else if !foreground {
            // Keep ClickTool's refusal code, reason, and recovery guidance.
            return Err(focus);
        }
    }

    // Some renderer surfaces do not expose a usable AX focus action. The
    // explicit foreground rung retains its real-click fallback for them.
    let mut click_args = focus_click_args(pid, x, y, "foreground", "press", native_pixels);
    if let Some(wid) = window_id {
        click_args["window_id"] = serde_json::json!(wid);
    }
    if let Some(ref s) = session {
        click_args["session"] = serde_json::json!(s);
    }
    if let Some(ref s) = session_id {
        click_args["_session_id"] = serde_json::json!(s);
    }
    if from_zoom {
        click_args["from_zoom"] = serde_json::json!(true);
    }
    let focus = click::ClickTool::new(state.clone())
        .invoke(click_args)
        .await;
    if focus.is_error == Some(true) {
        // Keep ClickTool's refusal code, reason, and recovery guidance.
        return Err(focus);
    }
    // Let the renderer register focus before the keystrokes.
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

/// The ClickTool arguments for one rung of [`focus_by_pixel`]. A point that is
/// already in native window pixels (a web element's AX centre) is marked so
/// ClickTool does not rescale it by the last screenshot's ratio (#9155);
/// caller pixels stay in screenshot space.
fn focus_click_args(
    pid: i32,
    x: f64,
    y: f64,
    delivery_mode: &str,
    action: &str,
    native_pixels: bool,
) -> serde_json::Value {
    let mut args = serde_json::json!({
        "pid": pid, "x": x, "y": y,
        "delivery_mode": delivery_mode,
        "action": action,
    });
    if native_pixels {
        args[cua_driver_core::snapshot_store::NATIVE_WINDOW_PIXELS_ARG] = serde_json::json!(true);
    }
    args
}

#[cfg(test)]
mod pixel_focus_refusal_tests {
    use super::*;
    use crate::ax::snapshot::AxSnapshot;
    use cua_driver_core::authorization::PermissionMode;
    use cua_driver_core::protocol::{Content, ToolResult};
    use cua_driver_core::session_authorization::{
        EffectiveAuthorizationContext, SessionAuthorizationRegistry, SessionModeCeiling,
    };
    use cua_driver_core::snapshot_store::NATIVE_WINDOW_PIXELS_ARG;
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
        registry.register(Box::new(click::ClickTool::new(state.clone())));
        registry.register(Box::new(type_text::TypeTextTool::new(state)));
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
            let expected = click::ClickTool::new(state.clone())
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
                pid,
                Some(wid),
                12.0,
                34.0,
                foreground,
                Some("pixel-focus-refusal".into()),
                None,
                false,
                false,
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
            let expected = click::ClickTool::new(state.clone())
                .invoke(click_args)
                .await;
            let structured = expected
                .structured_content
                .as_ref()
                .expect("structured refusal");
            assert_eq!(structured["code"], "px_window_not_found");
            let actual = focus_by_pixel(
                &state,
                pid,
                Some(wid),
                12.0,
                34.0,
                foreground,
                Some("pixel-focus-refusal-native".into()),
                None,
                false,
                true,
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

        // Once a screenshot frame exists for the session, ClickTool refuses
        // with px_window_not_found; keeping that structured payload intact lets
        // ToolRegistry attach both hint and next_call.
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
            structured["hint"]
                .as_str()
                .is_some_and(|hint| !hint.is_empty()),
            "ToolRegistry must attach recovery hint for preserved refusal code",
        );
        assert_eq!(
            structured["next_call"],
            serde_json::json!({
                "tool": "list_windows",
                "arguments": { "pid": pid },
            }),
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
    let deadline = std::time::Instant::now() + PX_FOCUS_SETTLE;
    loop {
        tokio::time::sleep(PX_FOCUS_POLL).await;
        if element_holds_keyboard_focus(pid, window_id, target, false, foreground).await {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
    }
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
    use core_foundation::base::{CFRelease, CFTypeRef};
    let target = target_ptr as crate::ax::bindings::AXUIElementRef;
    let in_window = |element| match window_id {
        Some(wid) if require_window => {
            crate::ax::exact_target::element_window_id(element).is_some_and(|window| window.is(wid))
        }
        _ => true,
    };
    let focused = crate::ax::bindings::focused_element_of_pid(pid);
    let (focused_in_other_window, focused_is_target_or_descendant) = match focused {
        Some(focused) => {
            let same_window = in_window(focused);
            let matches =
                same_window && crate::fast_path_guard::is_self_or_ancestor(focused, target);
            CFRelease(focused as CFTypeRef);
            (!same_window, matches)
        }
        None => (false, false),
    };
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
    let deadline = std::time::Instant::now() + PX_FOCUS_SETTLE;
    loop {
        tokio::time::sleep(PX_FOCUS_POLL).await;
        if pixel_focus_landed(pid, window_id, x, y).await {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
    }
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
    use core_foundation::base::{CFRelease, CFTypeRef};
    let Some(wid) = window_id else {
        return false;
    };
    tokio::task::spawn_blocking(move || {
        let Ok(frame) = px_frame::resolve_window_px_frame(wid) else {
            return false;
        };
        let (screen_x, screen_y, _, _) = frame.to_screen(x, y);
        unsafe {
            let in_window = |element| {
                !require_window
                    || crate::ax::exact_target::element_window_id(element)
                        .is_some_and(|window| window.is(wid))
            };
            let Some(focused) = crate::ax::bindings::focused_element_of_pid(pid) else {
                return false;
            };
            if !in_window(focused) {
                CFRelease(focused as CFTypeRef);
                return false;
            }
            let focused_role = crate::ax::bindings::copy_string_attr(focused, "AXRole");
            let hit = crate::ax::bindings::element_at_screen_position(pid, screen_x, screen_y);
            let hit_in_window = hit.is_some_and(in_window);
            let focused_within_hit = hit_in_window
                && hit.is_some_and(|hit| crate::fast_path_guard::is_self_or_ancestor(focused, hit));
            let hit_reports_focus = hit_in_window
                && hit.is_some_and(|hit| {
                    crate::ax::bindings::copy_bool_attr(hit, "AXFocused") == Some(true)
                });
            let hit_is_web_document = (focused_within_hit || hit_reports_focus)
                && hit.is_some_and(|hit| {
                    crate::ax::bindings::copy_string_attr(hit, "AXRole")
                        .as_deref()
                        .is_some_and(crate::ax::tree::is_web_content_role)
                });
            let evidence = PixelFocusEvidence {
                focused_covers_point: crate::ax::bindings::element_screen_rect(focused)
                    .is_some_and(|rect| point_within_rect(rect, screen_x, screen_y)),
                focused_within_hit,
                focused_is_text_input: focused_role
                    .as_deref()
                    .is_some_and(type_text::is_text_input_role),
                focused_is_web_document: focused_role
                    .as_deref()
                    .is_some_and(crate::ax::tree::is_web_content_role),
                hit_reports_focus,
                hit_is_web_document,
            };
            if let Some(hit) = hit {
                CFRelease(hit as CFTypeRef);
            }
            CFRelease(focused as CFTypeRef);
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

/// Runtime-mutable driver configuration persisted across calls within a session.
pub struct DriverConfig {
    /// Max screenshot dimension (0 = no limit). Applied during screenshot/zoom:
    /// the long edge is downscaled to this before encoding.
    ///
    /// Default 1366. High-resolution Claude models read images up to 2576 px
    /// at ~w*h/750 tokens each, so a 1568x882 capture costs ~1.8k tokens and a
    /// 1366x768 one ~1.4k; Anthropic's computer-use guidance names 1366x768 as
    /// a lower-cost size with strong performance. Callers that need more
    /// detail use `zoom` or a per-call/session `max_image_dimension`.
    pub max_image_dimension: u32,
}

impl Default for DriverConfig {
    fn default() -> Self {
        Self {
            max_image_dimension: DEFAULT_MAX_IMAGE_DIMENSION,
        }
    }
}

/// Path to the persistent JSON config file shared by the CLI and MCP session.
pub fn config_file_path() -> std::path::PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    std::path::PathBuf::from(format!("{home}/.cua-driver/config.json"))
}

/// Load `DriverConfig` from `~/.cua-driver/config.json`, falling back to
/// defaults for any missing or unrecognised keys.  Called at MCP startup so
/// that `cua-driver config set max_image_dimension 1024` carries over into
/// the next MCP session without requiring a per-call `set_config`.
pub fn load_driver_config() -> DriverConfig {
    let mut cfg = DriverConfig::default();
    let path = config_file_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(_) => return cfg, // no file yet — use defaults
    };
    let json: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => return cfg, // malformed file — use defaults
    };
    if let Some(v) = json.get("max_image_dimension").and_then(|v| v.as_u64()) {
        if let Ok(v32) = u32::try_from(v) {
            cfg.max_image_dimension = v32;
        }
    }
    cua_driver_core::walk_defaults::load_active(get_window_state::WALK_LIMITS);
    cfg
}

/// Convert uncapped native pixels from `get_desktop_state` into logical points.
/// Capped coordinates are scaled back by `desktop_capture_scale` at dispatch.
pub fn desktop_screenshot_point(x: f64, y: f64) -> (f64, f64) {
    let ratio = get_screen_size::main_screen_size().map_or(1.0, |(_, _, s)| s);
    desktop_screenshot_point_for_scale(x, y, ratio)
}

pub(crate) fn desktop_screenshot_point_for_scale(x: f64, y: f64, scale_factor: f64) -> (f64, f64) {
    (x / scale_factor, y / scale_factor)
}

/// Persist a single key/value pair to `~/.cua-driver/config.json`.
/// Merges with any existing file contents so other keys are preserved.
/// Returns `Err` if the directory cannot be created or the file cannot be written.
pub fn write_driver_config_key(key: &str, value: &serde_json::Value) -> Result<(), String> {
    let path = config_file_path();
    let mut json: serde_json::Value = path
        .exists()
        .then(|| std::fs::read_to_string(&path).ok())
        .flatten()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    json[key] = value.clone();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let body = serde_json::to_string_pretty(&json).map_err(|e| e.to_string())?;
    std::fs::write(&path, body).map_err(|e| e.to_string())?;
    Ok(())
}

/// Per-session config overrides layered over the global persisted `DriverConfig`.
///
/// Named MCP sessions get in-memory overrides keyed by `_session_id`.
/// Anonymous CLI calls update the shared on-disk defaults. Missing fields
/// inherit the global value.
#[derive(Clone, Default)]
pub struct ConfigOverrides {
    pub max_image_dimension: Option<u32>,
}

/// Thread-safe map of `session_id` → `ConfigOverrides`, mirroring
/// `CursorRegistry`'s registry shape. Cleared per session on `session_end`.
pub struct SessionConfigRegistry {
    inner: std::sync::Mutex<HashMap<String, ConfigOverrides>>,
}

impl SessionConfigRegistry {
    pub fn new() -> Self {
        Self {
            inner: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Merge `delta` into `session`'s overrides (only the `Some` fields of
    /// `delta` overwrite; existing overrides for unset fields are preserved).
    pub fn set(&self, session: &str, delta: ConfigOverrides) {
        // Write-boundary resurrection guard: keyed by session_id, so an
        // in-flight set_config that lands AFTER session_end (passed the dispatch
        // gate, then the proxy died and the reaper cleared this session's
        // overrides) must NOT re-create the entry — it would be invisible and
        // never reaped again. `fire_session_end` marks ENDED_SESSIONS *before*
        // running the config-clear hook, so this check is authoritative.
        if cua_driver_core::session::is_session_ended(session) {
            return;
        }
        let mut map = self.inner.lock().unwrap();
        let entry = map.entry(session.to_owned()).or_default();
        if delta.max_image_dimension.is_some() {
            entry.max_image_dimension = delta.max_image_dimension;
        }
    }

    /// Resolve the effective `max_image_dimension` for `session`, layering its
    /// override over the global `DriverConfig`. `session = None` (anonymous)
    /// returns the global value verbatim.
    pub fn effective_max_image_dimension(
        &self,
        session: Option<&str>,
        global: &DriverConfig,
    ) -> u32 {
        let ov = session.and_then(|s| self.inner.lock().unwrap().get(s).cloned());
        match ov {
            Some(ov) => ov.max_image_dimension.unwrap_or(global.max_image_dimension),
            None => global.max_image_dimension,
        }
    }

    /// Drop `session`'s overrides. No-op for an unknown id (so `session_end`
    /// for an anonymous / never-set session is harmless).
    pub fn clear(&self, session: &str) {
        self.inner.lock().unwrap().remove(session);
    }
}

impl Default for SessionConfigRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Shared state passed to all tools.
pub struct ToolState {
    pub snapshots: Arc<Snapshots>,
    pub cursor_registry: Arc<CursorRegistry>,
    pub(crate) capture_bindings: Arc<capture_binding::MacCaptureBindings>,
    /// The runtime registry's fast-path guard store.
    pub(crate) guard_store: Arc<cua_driver_core::fast_path::store::GuardStore>,
    /// Global, disk-persisted config — the base layer and the only one the
    /// anonymous session / CLI writes.
    pub config: Arc<std::sync::RwLock<DriverConfig>>,
    /// Per-MCP-session in-memory config overrides layered over `config`.
    pub session_config: Arc<SessionConfigRegistry>,
    /// Open CDP connections, one per port, reused across `insert_text` /
    /// `type_keystrokes` calls instead of reconnecting fresh every time —
    /// see `CdpSessionCache` for why (Chrome's "allow remote debugging"
    /// popup fires on every new connection, not once per session).
    pub cdp_sessions: Arc<crate::browser::CdpSessionCache>,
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
            Arc::new(cua_driver_core::fast_path::store::GuardStore::new()),
            cursor_overlay_available,
            None,
            host_owns_permission_ux,
            host_bundle_id,
        )
    }

    fn new_with_runtime_services(
        capture_service: Arc<cua_driver_core::capture_runtime::CaptureService>,
        guard_store: Arc<cua_driver_core::fast_path::store::GuardStore>,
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
            guard_store,
            // Load persisted config from ~/.cua-driver/config.json so that
            // `cua-driver config set` changes carry over into MCP sessions.
            config: Arc::new(std::sync::RwLock::new(load_driver_config())),
            session_config: Arc::new(SessionConfigRegistry::new()),
            cdp_sessions: Arc::new(crate::browser::CdpSessionCache::new()),
            cursor_overlay_available,
            cursor_overlay_unavailable_reason,
            host_owns_permission_ux,
            host_bundle_id,
        }
    }

    pub(crate) fn cursor_overlay_unavailable(&self) -> cua_driver_core::protocol::ToolResult {
        cursor_overlay_unavailable_with_reason(
            self.cursor_overlay_unavailable_reason.unwrap_or(
                cua_driver_core::agent_cursor::OverlayUnavailableReason::NotEnabledByHost,
            ),
        )
    }
}

/// The target pid of an element-addressable call. An explicit `pid` wins; a
/// call that carries only an `element_token` takes the pid the token was
/// minted for, as the schemas promise ("the token carries it"). A pid that
/// draws a system security or consent prompt is refused: its windows are the
/// user's to answer.
pub(super) fn target_pid(
    state: &ToolState,
    args: &serde_json::Value,
) -> Result<i32, cua_driver_core::protocol::ToolResult> {
    use cua_driver_core::tool_args::ArgsExt;
    let pid = if args.get("pid").is_some_and(|pid| !pid.is_null()) {
        Some(args.require_i32("pid")?)
    } else {
        state.snapshots.pid_for_token(args)
    };
    if let Some(pid) = pid {
        crate::security_prompt::refuse_pid(
            cua_driver_core::security_prompt::PromptInput::from_args(args),
            pid,
        )?;
        return Ok(pid);
    }
    if args
        .get("element_token")
        .is_some_and(|token| !token.is_null())
    {
        // The token is gone, but a recently retired snapshot still says whose
        // it was, so the refusal can name what is current for that process.
        return Err(cua_driver_core::element_token::stale_token_without_pid(
            state.snapshots.token_owner(args),
        ));
    }
    Err(cua_driver_core::protocol::ToolResult::error(
        "Missing required integer field: pid. Pass pid, or pass an element_token from the \
         current get_window_state (a token names its own pid).",
    ))
}

pub(super) fn screenshot_scale(
    state: &ToolState,
    args: &serde_json::Value,
    pid: i32,
    window_id: Option<u32>,
) -> Result<f64, cua_driver_core::protocol::ToolResult> {
    state
        .snapshots
        .screenshot_scale(pid, window_id.map(u64::from), args)
}

pub(super) fn zoom_context(
    state: &ToolState,
    args: &serde_json::Value,
    pid: i32,
    window_id: Option<u32>,
) -> Result<ZoomContext, cua_driver_core::protocol::ToolResult> {
    state.snapshots.zoom(
        pid,
        window_id.map(u64::from),
        args.get("_session_id").and_then(serde_json::Value::as_str),
    )
}

pub(crate) fn cursor_overlay_unavailable() -> cua_driver_core::protocol::ToolResult {
    cursor_overlay_unavailable_with_reason(
        cua_driver_core::agent_cursor::OverlayUnavailableReason::NotEnabledByHost,
    )
}

pub(crate) fn cursor_overlay_unavailable_with_reason(
    reason: cua_driver_core::agent_cursor::OverlayUnavailableReason,
) -> cua_driver_core::protocol::ToolResult {
    use cua_driver_core::agent_cursor::OverlayUnavailableReason;
    let detail = match reason {
        OverlayUnavailableReason::NotEnabledByHost => {
            "this runtime owner has no certified AppKit main-thread host adapter (or overlay was \
             disabled with `--no-overlay`); use a GUI private worker or standalone service for \
             cursor-overlay controls"
        }
        OverlayUnavailableReason::NoGraphicAccess => {
            "this process has no Window Server graphic-session access; use a GUI private worker \
             or standalone service for cursor-overlay controls"
        }
        OverlayUnavailableReason::NoDisplay => {
            "no active macOS display layout is available to host the cursor overlay"
        }
        OverlayUnavailableReason::SpawnFailed => {
            "failed to spawn the macOS overlay render loop thread"
        }
        OverlayUnavailableReason::RendererNotStarted => {
            "the macOS AppKit overlay render loop did not start in time (ensure the host calls \
             run_on_main_thread)"
        }
        OverlayUnavailableReason::RendererStopped => {
            "the macOS overlay render loop or AppKit event loop has stopped"
        }
        OverlayUnavailableReason::CommandQueueFull => {
            "the macOS overlay command queue is full and not draining"
        }
        OverlayUnavailableReason::SuppressedForSession => {
            "the agent cursor overlay is suppressed for this human-origin session"
        }
        OverlayUnavailableReason::InitializationFailed
        | OverlayUnavailableReason::UnsupportedCompositor => {
            "the macOS overlay renderer failed to initialize"
        }
    };
    cua_driver_core::agent_cursor::cursor_overlay_unavailable(
        "macos_cursor_overlay",
        reason,
        format!("macOS agent cursor overlay is unavailable: {detail}"),
    )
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
    cua_driver_core::desktop_state::desktop().install(crate::events::watch);
    let state = Arc::new(ToolState::new_with_runtime_services(
        registry.capture_service(),
        registry.guard_store(),
        cursor_overlay_available,
        cursor_overlay_unavailable_reason,
        host_owns_permission_ux,
        host_bundle_id,
    ));
    {
        let state = state.clone();
        registry.set_token_window_resolver(Arc::new(move |args| {
            state.snapshots.window_for_token(args)
        }));
    }
    let cursor_outcome_reader = {
        let cursor_registry = state.cursor_registry.clone();
        cua_driver_core::session::register_scoped_cursor_outcome_reader(std::sync::Arc::new(
            move |session_id| {
                let state = cursor_registry.get(session_id);
                let motion_customized = state.is_some()
                    && crate::cursor::overlay::current_motion(session_id)
                        != cursor_overlay::MotionConfig::default();
                let active_cursor_count = cursor_registry
                    .all_states()
                    .iter()
                    .filter(|state| state.config.cursor_id != "default")
                    .count()
                    .max(1);
                match state {
                    Some(state) => cua_driver_core::session::bounded_cursor_outcome(
                        true,
                        state.config.enabled,
                        crate::cursor::overlay::is_visible_for_session(session_id),
                        Some(state.config.theme_id.as_str()),
                        motion_customized,
                        active_cursor_count,
                    ),
                    None => cua_driver_core::session::bounded_cursor_outcome(
                        false,
                        false,
                        false,
                        None,
                        false,
                        active_cursor_count,
                    ),
                }
            },
        ))
    };
    registry.retain_cursor_outcome_reader(cursor_outcome_reader);
    if let Some(runtime_scope) = cua_driver_core::tool::current_dispatch_runtime_scope() {
        let prefix = format!("__cua_runtime_{runtime_scope}:");
        let cursor_registry = state.cursor_registry.clone();
        let capture_bindings = state.capture_bindings.clone();
        registry.retain_runtime_cleanup(move || {
            capture_bindings.retire_runtime();
            for cursor in cursor_registry
                .all_states()
                .into_iter()
                .filter(|cursor| cursor.config.cursor_id.starts_with(&prefix))
            {
                cursor_registry.remove(&cursor.config.cursor_id);
                crate::cursor::overlay::remove_cursor(cursor.config.cursor_id);
            }
        });
    }
    // Share the element cache with the recording-hook layer so it can
    // resolve element_index → window-local screenshot coords for click.png.
    cua_driver_core::snapshot_store::register_runtime_store(&state.snapshots);
    crate::recording_hooks::install();

    // Drop a disconnecting session's config overrides + owned cursor on
    // `session_end`. The daemon fans the session id out to this hook;
    // recording ownership is handled separately on the core RecordingSession.
    {
        let session_config = state.session_config.clone();
        let snapshots = state.snapshots.clone();
        let cursor_registry = state.cursor_registry.clone();
        let capture_bindings = state.capture_bindings.clone();
        let registration =
            cua_driver_core::session::register_scoped_session_end_hook(move |session_id| {
                session_config.clear(session_id);
                snapshots.retire_session_screenshots(session_id);
                capture_bindings.retire_session(session_id);
                // Per-session agent cursor: the session_id is the cursor key when
                // the caller gave no explicit cursor_id, so dropping it here both
                // prunes the metadata registry and stops the overlay painting that
                // session's cursor. Both paths guard "default" so the anonymous /
                // one-shot cursor survives. Anonymous sessions that never created a
                // cursor are a harmless no-op.
                cursor_registry.remove(session_id);
                crate::cursor::overlay::remove_cursor(session_id.to_owned());
            });
        registry.retain_session_end_hook(registration);
        let revive_registration =
            cua_driver_core::session::register_scoped_session_revive_hook(move |session_id| {
                crate::cursor::overlay::revive_cursor(session_id.to_owned());
            });
        registry.retain_session_revive_hook(revive_registration);
    }

    registry.register(Box::new(list_apps::ListAppsTool));
    registry.register(Box::new(list_windows::ListWindowsTool));
    registry.register(Box::new(get_window_state::GetWindowStateTool::new(
        state.clone(),
    )));
    registry.register(Box::new(
        cua_driver_core::expectation::VerifyStateTool::new(Arc::new(
            cua_driver_core::expectation::ToolObservationProvider::new(
                Arc::new(list_windows::ListWindowsTool),
                Arc::new(get_window_state::GetWindowStateTool::new(state.clone())),
            ),
        )),
    ));
    registry.register(Box::new(launch_app::LaunchAppTool));
    registry.register(Box::new(kill_app::KillAppTool));
    registry.register(Box::new(agent_display::AgentDisplayTool));
    let pid_window_candidates: WindowTargetCandidates = Arc::new(pid_window_target_candidates);
    registry.register(pid_window_guarded(
        bring_to_front::BringToFrontTool,
        &pid_window_candidates,
    ));
    registry.register(Box::new(set_window_frame::SetWindowFrameTool));
    registry.register(Box::new(invoke_menu::InvokeMenuTool));
    registry.register(pid_window_guarded(
        click::ClickTool::new(state.clone()),
        &pid_window_candidates,
    ));
    registry.register(pid_window_guarded(
        double_click::DoubleClickTool::new(state.clone()),
        &pid_window_candidates,
    ));
    registry.register(pid_window_guarded(
        right_click::RightClickTool::new(state.clone()),
        &pid_window_candidates,
    ));
    registry.register(pid_window_guarded(
        drag::DragTool::new(state.clone()),
        &pid_window_candidates,
    ));
    registry.register(pid_keyboard_guarded(
        type_text::TypeTextTool::new(state.clone()),
        &pid_window_candidates,
    ));
    registry.register(pid_keyboard_guarded(
        press_key::PressKeyTool::new(state.clone()),
        &pid_window_candidates,
    ));
    registry.register(pid_keyboard_guarded(
        hotkey::HotkeyTool::new(state.clone()),
        &pid_window_candidates,
    ));
    registry.register(pid_window_guarded(
        set_value::SetValueTool::new(state.clone()),
        &pid_window_candidates,
    ));
    registry.register(pid_window_guarded(
        scroll::ScrollTool::new(state.clone()),
        &pid_window_candidates,
    ));
    cua_driver_core::clipboard::register_clipboard_tools(
        registry,
        Arc::new(clipboard::MacosClipboard::new()),
    );
    registry.register(Box::new(get_screen_size::GetScreenSizeTool));
    registry.register(Box::new(get_desktop_state::GetDesktopStateTool::new(
        state.clone(),
    )));
    registry.register(Box::new(get_cursor_position::GetCursorPositionTool));
    registry.register(Box::new(move_cursor::MoveCursorTool::new(state.clone())));
    registry.register(Box::new(cursor_tools::SetAgentCursorEnabledTool::new(
        state.clone(),
    )));
    registry.register(Box::new(cursor_tools::SetAgentCursorMotionTool::new(
        state.clone(),
    )));
    registry.register(Box::new(cursor_tools::SetAgentCursorThemeTool::new(
        state.clone(),
    )));
    registry.register(Box::new(cursor_tools::SetAgentCursorBadgeTool::new(
        state.clone(),
    )));
    registry.register(Box::new(cursor_tools::GetAgentCursorStateTool::new(
        state.clone(),
    )));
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
    registry.register(Box::new(get_config::GetConfigTool::new(state.clone())));
    registry.register(Box::new(set_config::SetConfigTool::new(state.clone())));
    registry.register(Box::new(zoom::ZoomTool {
        state: state.clone(),
    }));
    // Cross-platform `page` tool definition lives in mcp-server; macOS plugs in
    // its Apple-Events / CDP / AX-tree backend here.
    registry.register(Box::new(cua_driver_core::page::PageTool::new(Arc::new(
        page::MacOsPageBackend::new(state.clone()),
    ))));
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

#[cfg(test)]
mod session_config_guard_tests {
    use super::*;
    use cua_driver_core::session::fire_session_end;

    fn overrides(max_dim: u32) -> ConfigOverrides {
        ConfigOverrides {
            max_image_dimension: Some(max_dim),
        }
    }

    #[test]
    fn ended_session_config_set_is_noop() {
        // THE FIX (config side): an ended session id keys the overrides map, so
        // an in-flight set_config after session_end must not re-create the entry
        // the reaper's clear hook removed. effective then falls back to global.
        let reg = SessionConfigRegistry::new();
        let global = DriverConfig::default();
        let sid = "wb-config-ended-Q9R8S7";
        fire_session_end(sid);
        assert!(cua_driver_core::session::is_session_ended(sid));

        reg.set(sid, overrides(800));
        let dim = reg.effective_max_image_dimension(Some(sid), &global);
        assert_eq!(
            dim, global.max_image_dimension,
            "ended session must not get an override entry"
        );
    }

    #[test]
    fn live_session_config_set_takes_effect() {
        let reg = SessionConfigRegistry::new();
        let global = DriverConfig::default();
        let sid = "wb-config-live-T1U2V3";
        assert!(!cua_driver_core::session::is_session_ended(sid));
        reg.set(sid, overrides(800));
        let dim = reg.effective_max_image_dimension(Some(sid), &global);
        assert_eq!(dim, 800, "live session override must apply");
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
                Box::new(click::ClickTool::new(state.clone())),
                serde_json::json!({"pid": pid, "window_id": 1, "x": 5, "y": 5}),
            ),
            (
                "double_click",
                Box::new(double_click::DoubleClickTool::new(state.clone())),
                serde_json::json!({"pid": pid, "window_id": 1, "x": 5, "y": 5}),
            ),
            (
                "right_click",
                Box::new(right_click::RightClickTool::new(state.clone())),
                serde_json::json!({"pid": pid, "window_id": 1, "x": 5, "y": 5}),
            ),
            (
                "scroll",
                Box::new(scroll::ScrollTool::new(state.clone())),
                serde_json::json!({"pid": pid, "window_id": 1, "direction": "down"}),
            ),
            (
                "drag",
                Box::new(drag::DragTool::new(state.clone())),
                serde_json::json!({"pid": pid, "window_id": 1, "from_x": 1, "from_y": 1, "to_x": 2, "to_y": 2}),
            ),
            (
                "type_text",
                Box::new(type_text::TypeTextTool::new(state.clone())),
                serde_json::json!({"pid": pid, "window_id": 1, "text": "x"}),
            ),
            (
                "press_key",
                Box::new(press_key::PressKeyTool::new(state.clone())),
                serde_json::json!({"pid": pid, "window_id": 1, "key": "return"}),
            ),
            (
                "hotkey",
                Box::new(hotkey::HotkeyTool::new(state.clone())),
                serde_json::json!({"pid": pid, "window_id": 1, "keys": ["cmd", "a"]}),
            ),
            (
                "set_value",
                Box::new(set_value::SetValueTool::new(state.clone())),
                serde_json::json!({"pid": pid, "window_id": 1, "element_index": 0, "value": "x"}),
            ),
            (
                "invoke_menu",
                Box::new(invoke_menu::InvokeMenuTool),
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
        let result = cursor_tools::SetAgentCursorEnabledTool::new(Arc::clone(&state))
            .invoke(serde_json::json!({"enabled": true, "session": "test"}))
            .await;
        assert_facility_unavailable(result);
        assert!(
            state.cursor_registry.get("test").is_none(),
            "refused enable must not mutate cursor_registry"
        );

        let state_result = cursor_tools::GetAgentCursorStateTool::new(Arc::clone(&state))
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
            Arc::new(cua_driver_core::fast_path::store::GuardStore::new()),
            false,
            Some(OverlayUnavailableReason::NoGraphicAccess),
            false,
            None,
        ));
        let enabled = cursor_tools::SetAgentCursorEnabledTool::new(Arc::clone(&state))
            .invoke(serde_json::json!({"enabled": true, "session": "headless"}))
            .await;
        assert_eq!(
            enabled.structured_content.as_ref().unwrap()["refusal"]["reason"],
            "no_graphic_access"
        );
        assert_facility_unavailable(enabled);

        let queried = cursor_tools::GetAgentCursorStateTool::new(state)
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
        let result = move_cursor::MoveCursorTool::new(state)
            .invoke(serde_json::json!({"x": 10, "y": 20, "session": "test"}))
            .await;
        assert_facility_unavailable(result);
    }
}

#[cfg(test)]
mod focus_click_args_tests {
    use super::focus_click_args;
    use crate::ax::snapshot::AxSnapshot;
    use cua_driver_core::snapshot_store::{SnapshotStore, NATIVE_WINDOW_PIXELS_ARG};

    #[test]
    fn a_web_element_point_is_not_rescaled_by_the_screenshot_ratio() {
        // #9155: web_ax_focus_point returns native window pixels. Without the
        // marker, ClickTool multiplied them by the last screenshot's downscale
        // ratio (a miss), or refused when the latest read had no screenshot.
        for (delivery, action) in [("background", "focus"), ("foreground", "press")] {
            let store = SnapshotStore::new();
            store.publish(1, 2, AxSnapshot::from_nodes(&[]));
            let native = focus_click_args(1, 280.0, 510.0, delivery, action, true);
            assert_eq!(native[NATIVE_WINDOW_PIXELS_ARG], serde_json::json!(true));
            assert_eq!(store.screenshot_scale(1, Some(2), &native).unwrap(), 1.0);
            let caller = focus_click_args(1, 280.0, 510.0, delivery, action, false);
            assert!(caller.get(NATIVE_WINDOW_PIXELS_ARG).is_none());
            let refusal = store.screenshot_scale(1, Some(2), &caller).unwrap_err();
            assert_eq!(
                refusal.structured_content.unwrap()["code"],
                "screenshot_context_missing"
            );

            store
                .publish_for_session(1, 2, AxSnapshot::from_nodes(&[]), None, Some(2.5))
                .unwrap();
            assert_eq!(store.screenshot_scale(1, Some(2), &native).unwrap(), 1.0);
            assert_eq!(store.screenshot_scale(1, Some(2), &caller).unwrap(), 2.5);
        }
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
}

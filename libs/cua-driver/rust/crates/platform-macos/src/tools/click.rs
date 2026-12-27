// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! click tool — matches the Swift reference ClickTool.swift.
//!
//! Two addressing modes:
//!
//! * **AX path** (`element_token`): performs AXAction on the cached
//!   element. Fires via AX RPC — the target app never needs to be frontmost.
//!   Extra behaviors vs. the naive dispatch:
//!   - AXTextField / AXTextArea inside web content (AXWebArea): wait for DOM focus
//!     (event driven, capped at 800 ms by `CUA_DRIVER_WEBKIT_SETTLE_MS`). Native text inputs return without it.
//!   - AXPopUpButton: appends the list of available options and redirects to set_value.
//!   - AXMenuButton / AXPopUpButton with no menu in the tree: waits (up to 1 s)
//!     until the menu the press opens is, so the next snapshot sees it.
//!   - Advertised-action warning if the element didn't list the requested action.
//!
//! * **Pixel path** (`x`, `y`): synthesises CGEvent mouse clicks and posts them to
//!   the target pid.

use crate::ax::exact_target::{sheet_target, Host, SheetTarget};
use crate::ax::snapshot::{ClickTarget, RetainedElement};

use cua_driver_core::background_input::BackgroundAction;
use cua_driver_core::desktop_state::{desktop, spawn_blocking, Dispatch};
use cua_driver_core::interactive_input::PointerButton;
use cua_driver_core::protocol::ToolResult;
use serde_json::Value;

use crate::apps;
use crate::ax::bindings::{
    ancestry, copy_bool_attr, copy_children, copy_element_attr, copy_string_attr,
    element_at_screen_position, is_self_or_ancestor, kAXErrorSuccess, perform_action,
    AXUIElementRef, Ax,
};
use crate::events::{AxSignal, AxWait};
use crate::input::mouse::{button_named, click_desktop, click_pid, Aim, PidClick};
use crate::key_focus_guard::{stacked, KEY_FOCUS};
use crate::window_change_detector::WindowChangeDetector;
use crate::windows::ActionWindowSnapshot;
use cua_driver_core::security_prompt::PromptInput;
use cursor_overlay::{CursorRegistry, OverlayCommand, OVERLAY};

use super::action_common::{
    input_refusal, run_guarded, run_input, BackgroundPixelFocus, KnownTarget,
};
use super::pixel_route::PixelClickRoute;
use super::ToolState;

/// Threshold above which `click` emits a `warn`-level timing summary.
/// Fast clicks stay at `debug` level; `ActionResult` enforces a closed output
/// schema (`additionalProperties: false`), so `timings_ms` is emitted via
/// structured tracing rather than added to `structured_content`.
const SLOW_CLICK_LOG_MS: u64 = 1_000;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
struct ClickTimings {
    aim: u64,
    aim_px_frame: u64,
    aim_gate: u64,
    aim_gate_gathers: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    aim_px_source: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    aim_px_desc_source: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    aim_gate_ax_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    aim_gate_lock_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    aim_gate_stop: Option<&'static str>,
    overlay: u64,
    menu_check: u64,
    hit_test: u64,
    popup_and_route: u64,
    prefocus: u64,
    focus_enter: u64,
    deliver: u64,
    focus_restore: u64,
    watch_detect: u64,
    total: u64,
}

fn elapsed_ms(started: std::time::Instant) -> u64 {
    started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

fn should_log_slow_click_timings(timings: &ClickTimings) -> bool {
    timings.total > SLOW_CLICK_LOG_MS
}

fn log_click_timings(
    pid: i32,
    window_id: Option<u32>,
    kind: &str,
    foreground: bool,
    ok: bool,
    timings: &ClickTimings,
) {
    if should_log_slow_click_timings(timings) {
        let timings_json = serde_json::to_string(timings).unwrap_or_default();
        tracing::warn!(
            pid,
            window_id = ?window_id,
            kind,
            foreground,
            ok,
            aim_ms = timings.aim,
            aim_px_frame_ms = timings.aim_px_frame,
            aim_gate_ms = timings.aim_gate,
            aim_gate_gathers = timings.aim_gate_gathers,
            aim_px_source = timings.aim_px_source,
            aim_px_desc_source = timings.aim_px_desc_source,
            aim_gate_ax_ms = timings.aim_gate_ax_ms,
            aim_gate_lock_ms = timings.aim_gate_lock_ms,
            aim_gate_stop = timings.aim_gate_stop,
            overlay_ms = timings.overlay,
            menu_check_ms = timings.menu_check,
            hit_test_ms = timings.hit_test,
            popup_and_route_ms = timings.popup_and_route,
            prefocus_ms = timings.prefocus,
            focus_enter_ms = timings.focus_enter,
            deliver_ms = timings.deliver,
            focus_restore_ms = timings.focus_restore,
            watch_detect_ms = timings.watch_detect,
            total_ms = timings.total,
            timings_ms = %timings_json,
            "click timing summary"
        );
    } else if tracing::enabled!(tracing::Level::DEBUG) {
        let timings_json = serde_json::to_string(timings).unwrap_or_default();
        tracing::debug!(
            pid,
            window_id = ?window_id,
            kind,
            foreground,
            ok,
            aim_ms = timings.aim,
            aim_px_frame_ms = timings.aim_px_frame,
            aim_gate_ms = timings.aim_gate,
            aim_gate_gathers = timings.aim_gate_gathers,
            aim_px_source = timings.aim_px_source,
            aim_px_desc_source = timings.aim_px_desc_source,
            aim_gate_ax_ms = timings.aim_gate_ax_ms,
            aim_gate_lock_ms = timings.aim_gate_lock_ms,
            aim_gate_stop = timings.aim_gate_stop,
            overlay_ms = timings.overlay,
            menu_check_ms = timings.menu_check,
            hit_test_ms = timings.hit_test,
            popup_and_route_ms = timings.popup_and_route,
            prefocus_ms = timings.prefocus,
            focus_enter_ms = timings.focus_enter,
            deliver_ms = timings.deliver,
            focus_restore_ms = timings.focus_restore,
            watch_detect_ms = timings.watch_detect,
            total_ms = timings.total,
            timings_ms = %timings_json,
            "click timing summary"
        );
    }
}

/// The completed dispatch path, not proof of focus or the click's effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ElementPointerDelivery {
    BackgroundCgEvent,
    ForegroundAssistedCgEvent,
    ForegroundHid,
}

fn element_pointer_result(
    pid: i32,
    idx: usize,
    gesture: &str,
    delivery: ElementPointerDelivery,
) -> ToolResult {
    let (label, path) = match delivery {
        ElementPointerDelivery::BackgroundCgEvent => ("background CGEvent", "cgevent"),
        ElementPointerDelivery::ForegroundAssistedCgEvent => (
            "CGEvent with foreground assist; activation not verified",
            "cgevent_fg",
        ),
        ElementPointerDelivery::ForegroundHid => ("foreground HID", "cgevent_fg"),
    };
    ToolResult::text(format!(
        "✅ Posted {gesture} to pid {pid} at element [{idx}] center \
         ({label}; not driver-verified — confirm via screenshot)."
    ))
    .with_structured(serde_json::json!({
        "path": path, "verified": false, "effect": "unverifiable"
    }))
}

/// Why an element can no longer take the click it was observed for.
#[derive(Debug)]
enum StaleTarget {
    SheetBlocked,
    IdentityChanged,
}
impl std::fmt::Display for StaleTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::SheetBlocked => "An attached sheet blocks this element, or its ancestry could not be read. Call get_window_state and target the sheet.",
            Self::IdentityChanged => cua_driver_core::element_token::STALE_TOKEN_ERROR,
        })
    }
}
impl std::error::Error for StaleTarget {}

impl StaleTarget {
    fn refusal(&self) -> ToolResult {
        let message = self.to_string();
        ToolResult::error(&message).with_structured(serde_json::json!({
            "status": "refused", "refusal": { "code": "stale_element_token", "message": message }
        }))
    }
}

/// Check modal coverage and keep what holds the element from the same AX walk.
fn ensure_sheet_target(element: &RetainedElement) -> anyhow::Result<Host<Ax>> {
    match element.ax().and_then(sheet_target) {
        Some(SheetTarget::Clear(host)) => Ok(host),
        Some(SheetTarget::Blocked) | None => anyhow::bail!(StaleTarget::SheetBlocked),
    }
}

fn ensure_observed_identity(element: &RetainedElement) -> anyhow::Result<()> {
    if !element.observed_identity_is_current() {
        anyhow::bail!(StaleTarget::IdentityChanged);
    }
    Ok(())
}

/// The refusal behind a click that sent nothing, or `None` for a plain failure.
fn click_refusal(
    pid: i32,
    wid: u32,
    foreground: bool,
    error: &anyhow::Error,
) -> Option<ToolResult> {
    if let Some(stale) = error.downcast_ref::<StaleTarget>() {
        return Some(stale.refusal());
    }
    if let Some(refusal) = error.downcast_ref::<LinkPointRefusal>() {
        return Some(refusal.to_tool_result());
    }
    super::element_disabled_error(pid, wid, error, foreground).or_else(|| input_refusal(error))
}

/// Focus posture for the raw pixel transport after AX hit-testing has failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PixelActivationPolicy {
    /// Standard background delivery: suppress activation of the target.
    SuppressTarget,
    /// Left-click with a concrete window: intentionally make the target
    /// AppKit-active without raising it, while suppressing every other app.
    AllowTargetWithoutRaise,
    /// Explicit foreground rung owns its brief activation and restoration.
    ForegroundAssist,
}

/// Rewrite a right-button token press (including aliases like `click` and
/// `AXPress`) to `show_menu` so it never dispatches as a left press or routes
/// to a left pixel click.
fn resolve_element_click_action(button: &str, action: String) -> String {
    if button == "right" && crate::input::ax_actions::map_action(&action).ok() == Some("AXPress") {
        "show_menu".into()
    } else {
        action
    }
}

/// Whether a token click targets an `AXLink` whose action list is confirmed and
/// omits `AXPress`, so it should delegate to the coordinate-click path at the
/// link's center. Inline SwiftUI links expose no AX actions and fail `AXPress`
/// with `-25200` (`kAXErrorFailure`), while a real click at the link's center
/// opens them. Links that advertise `AXPress` stay on the semantic AX path, and
/// unreadable action reads fail closed.
fn should_route_link_click_to_pixel(
    action: &str,
    button: &str,
    role: &str,
    advertised: &[String],
    actions_confirmed: bool,
) -> bool {
    button == "left"
        && role == "AXLink"
        && actions_confirmed
        && crate::input::ax_actions::map_action(action).ok() == Some("AXPress")
        && !advertised.iter().any(|name| name == "AXPress")
}

/// Whether the background pixel path may probe `AXUIElementCopyElementAtPosition`
/// and satisfy the click with `AXPress` instead of posting a routed pointer
/// event. Element-originated link clicks skip the hit-test because we already
/// addressed a link without `AXPress`, and a SwiftUI hit-test can return an
/// enclosing `AXStaticText` or pressable row container instead of the link.
fn should_run_px_hit_test(
    from_element: bool,
    button: &str,
    count: usize,
    modifiers: &[String],
) -> bool {
    !from_element && button == "left" && count == 1 && modifiers.is_empty()
}

/// The window id to stamp and focus for a coordinate click at an element's
/// center. When a snapshot of a parent window indexed a control inside an
/// attached sheet, `element_window.own` is the sheet's own `CGWindowID` and
/// `is(requested_wid)` holds; targeting `own` computes sheet-local coordinates
/// and routes events to the sheet rather than the parent window behind it.
fn pixel_target_window_id(
    requested_wid: u32,
    element_window: Option<crate::ax::exact_target::AxWindowId>,
) -> u32 {
    element_window
        .filter(|window| window.own != 0 && window.is(requested_wid))
        .map_or(requested_wid, |window| window.own)
}

/// Why the centre of a link that takes no AXPress cannot be clicked now.
#[derive(Clone, Debug, PartialEq)]
enum LinkPointRefusal {
    WindowNotFound {
        window_id: u32,
    },
    /// The centre is unknown or not visible. Says where it is and what to do.
    NotVisible(String),
}

impl std::fmt::Display for LinkPointRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WindowNotFound { window_id } => {
                write!(
                    f,
                    "click: window {window_id} has no live frame to click in."
                )
            }
            Self::NotVisible(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for LinkPointRefusal {}

impl LinkPointRefusal {
    fn to_tool_result(&self) -> ToolResult {
        match *self {
            Self::WindowNotFound { window_id } => {
                super::px_frame::refusal(&super::px_frame::PxFrameError::WindowNotFound {
                    window_id,
                })
            }
            Self::NotVisible(_) => ToolResult::error(self.to_string()),
        }
    }
}

/// Whether `[x, y, width, height]` is a real rectangle that holds `point`.
fn holds([x, y, width, height]: [f64; 4], (px, py): (f64, f64)) -> bool {
    let within = |start: f64, size: f64, at: f64| {
        [start, size, at].iter().all(|value| value.is_finite())
            && size > 0.0
            && (start..start + size).contains(&at)
    };
    within(x, width, px) && within(y, height, py)
}

/// The first `AXScrollArea` or `AXWebArea` among `ancestors`, up to their
/// window, sheet or application, with a frame that does not hold `point`, and
/// that frame.
fn find_clipping_viewport<E>(
    ancestors: impl Iterator<Item = E>,
    point: (f64, f64),
    role: impl Fn(&E) -> Option<String>,
    rect: impl Fn(&E) -> Option<[f64; 4]>,
) -> Option<(String, [f64; 4])> {
    const MAX_ANCESTORS: usize = 40;
    for current in ancestors.take(MAX_ANCESTORS) {
        let role = role(&current)?;
        match role.as_str() {
            "AXWindow" | "AXSheet" | "AXApplication" => break,
            "AXScrollArea" | "AXWebArea" => {
                if let Some(viewport) = rect(&current).filter(|rect| !holds(*rect, point)) {
                    return Some((role, viewport));
                }
            }
            _ => {}
        }
    }
    None
}

fn resolve_link_point_with(
    label: &str,
    window_id: u32,
    center: Option<(f64, f64)>,
    bounds: Option<crate::windows::WindowBounds>,
    clipping_viewport: impl FnOnce((f64, f64)) -> Option<(String, [f64; 4])>,
) -> Result<Aim, LinkPointRefusal> {
    let Some(center) = center.filter(|(x, y)| x.is_finite() && y.is_finite()) else {
        return Err(LinkPointRefusal::NotVisible(format!(
            "click: {label} advertises no AXPress and has no resolvable on-screen center for a \
             coordinate click. Scroll it into view or pass x, y from a fresh get_window_state \
             screenshot."
        )));
    };
    let bounds = bounds.ok_or(LinkPointRefusal::WindowNotFound { window_id })?;
    let window = [bounds.x, bounds.y, bounds.width, bounds.height];
    if !holds(window, (bounds.x, bounds.y)) {
        return Err(LinkPointRefusal::WindowNotFound { window_id });
    }
    let outside = |owner: String, area: &str, [x, y, width, height]: [f64; 4]| {
        let (local_x, local_y) = (center.0 - x, center.1 - y);
        Err(LinkPointRefusal::NotVisible(format!(
            "click: {label} center ({local_x:.1}, {local_y:.1}) pt lies outside {owner}'s \
             {width:.0}×{height:.0} pt {area}; coordinate click refused. Scroll it into view or \
             re-snapshot with get_window_state."
        )))
    };
    if !holds(window, center) {
        return outside(format!("window {window_id}"), "frame", window);
    }
    if let Some((role, viewport)) = clipping_viewport(center) {
        return outside(format!("enclosing {role}"), "viewport", viewport);
    }
    Ok(Aim::over(window_id, center, &bounds))
}

unsafe fn resolve_live_link_point(
    element: AXUIElementRef,
    label: &str,
    window_id: u32,
    center: Option<(f64, f64)>,
) -> Result<Aim, LinkPointRefusal> {
    let bounds = crate::windows::window_bounds_by_id(window_id);
    resolve_link_point_with(label, window_id, center, bounds, |point| {
        find_clipping_viewport(
            ancestry(element, usize::MAX).skip(1),
            point,
            |node| copy_string_attr(**node, "AXRole"),
            |node| crate::ax::bindings::element_screen_rect(**node),
        )
    })
}

fn format_element_origin_label(
    idx: usize,
    role: &str,
    title: Option<&str>,
    description: Option<&str>,
) -> String {
    let display = title
        .filter(|text| !text.is_empty())
        .or_else(|| description.filter(|text| !text.is_empty()))
        .unwrap_or_default();
    if display.is_empty() {
        format!("[{idx}] {role}")
    } else {
        format!("[{idx}] {role} \"{display}\"")
    }
}

fn format_pixel_click_message(
    button_label: &str,
    target: &str,
    origin_label: Option<&str>,
    route: PixelClickRoute,
) -> String {
    let note = super::pixel_route::delivery_note(route);
    match origin_label {
        Some(label) => format!(
            "✅ Posted {button_label} {target} at {label} center \
             ({note}; element advertises no AXPress)."
        ),
        None => format!("✅ Posted {button_label} {target} ({note})."),
    }
}

/// Roles whose click means "put the caret here" rather than "activate". AppKit
/// advertises no `AXPress` on any of them.
fn is_text_entry_role(role: &str) -> bool {
    matches!(
        role,
        "AXTextField"
            | "AXTextArea"
            | "AXSecureTextField"
            | "AXSearchField"
            | "AXComboBox"
            | "AXDateField"
            | "AXTimeField"
    )
}

fn selection_readback_confirms(
    before: bool,
    after: bool,
    has_modifiers: bool,
    prior_selected_peers_preserved: bool,
) -> bool {
    if has_modifiers {
        after != before && prior_selected_peers_preserved
    } else {
        after
    }
}

const SELECTION_READBACK_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);
const SELECTION_READBACK_POLL: std::time::Duration = std::time::Duration::from_millis(25);
const SELECTION_READBACK_STABILITY: std::time::Duration = std::time::Duration::from_millis(250);
/// How long a delivered click may take to show a selection that holds.
const SELECTION_CLICK_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(950);
/// How long a menu-opening press waits for its menu to reach the AX tree.
const MENU_OPEN_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1000);
/// The longest one AX read of the menu wait may block an unresponsive app.
const MENU_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(100);

/// Whether `ax_action` on `role` opens a menu that belongs to the element: a
/// SwiftUI `Menu` (AXMenuButton) or an AppKit popup button publishes it beside
/// or under the control. A menu bar item keeps its menu in the tree while
/// closed, and a context menu (AXShowMenu on any other role) belongs to no
/// element, so neither is waited for.
fn opens_menu(ax_action: &str, role: &str) -> bool {
    matches!(ax_action, "AXPress" | "AXShowMenu")
        && matches!(role, "AXMenuButton" | "AXPopUpButton")
}

/// Whether an AXMenu holding at least one item is among `element`'s children
/// or its siblings. SwiftUI publishes a `Menu`'s open menu in both places;
/// AppKit puts it under the popup button or menu bar item. Each read is
/// capped at `MENU_READ_TIMEOUT` and none starts after `deadline`, so an app
/// that stops answering cannot hold the caller past it.
unsafe fn menu_beside(element: AXUIElementRef, deadline: std::time::Instant) -> bool {
    use crate::ax::bindings::AXUIElementSetMessagingTimeout;
    let left = || deadline.saturating_duration_since(std::time::Instant::now());
    // Caps `node`'s next read at what is left of the budget; false, and no
    // read, once none is.
    let bound = |node: AXUIElementRef| {
        let budget = left();
        !budget.is_zero()
            && unsafe {
                AXUIElementSetMessagingTimeout(node, budget.min(MENU_READ_TIMEOUT).as_secs_f32())
            } == kAXErrorSuccess
            && !left().is_zero()
    };
    let mut nodes = Vec::new();
    if bound(element) {
        nodes = copy_children(element);
        if bound(element) {
            if let Some(parent) =
                copy_element_attr(element, "AXParent").filter(|parent| bound(**parent))
            {
                nodes.extend(copy_children(*parent));
            }
        }
    }
    // The element is the snapshot's; give it the walker's bound back.
    let _ = AXUIElementSetMessagingTimeout(element, crate::ax::tree::AX_MESSAGING_TIMEOUT_SECONDS);
    nodes.iter().any(|node| {
        bound(**node)
            && copy_string_attr(**node, "AXRole").as_deref() == Some("AXMenu")
            && bound(**node)
            && !copy_children(**node).is_empty()
    })
}

/// AXPress on a radio button or checkbox that advertises it: a press whose
/// effect the control's own AXValue shows.
fn is_toggle_press(ax_action: &str, role: &str, advertised: &[String]) -> bool {
    ax_action == "AXPress"
        && matches!(role, "AXRadioButton" | "AXCheckBox")
        && advertised.iter().any(|action| action == "AXPress")
}

/// Whether the background pixel hit-test acts on the element under the point
/// itself instead of falling through to the routed pixel click. An element
/// that does not advertise AXPress can still accept it as a no-op: an Excel
/// toolbar group, a Finder list cell or a LibreOffice Calc cell returns
/// success and nothing changes, which used to come back as a pressed click
/// (#7086, #4864). Web content (`in_web_content`: the element is or sits
/// inside an `AXWebArea`) is never pressed, advertised or not: an `AXPress`
/// drops the coordinates, so a canvas, a caret placement or a pointer handler
/// never sees the click (#5484). The routed pixel click reaches what is drawn
/// there, or refuses on a toolkit that cannot take it. The one exception, an
/// item of an open web popup, is pressed before this check
/// ([`crate::ax::web_popup`], #7696).
fn hit_test_acts_on(
    focus_only: bool,
    in_web_content: impl FnOnce() -> bool,
    advertised: impl FnOnce() -> Vec<String>,
) -> bool {
    focus_only || (!in_web_content() && advertised().iter().any(|action| action == "AXPress"))
}

/// AX errors that AppKit apps return from a press they performed (#3835).
/// Errors that mean the request never reached the app (illegal argument,
/// invalid element, API disabled) are not among them. Cannot complete is not
/// either: alone it proves nothing, so only
/// [`press_error_may_have_opened_sheet`] accepts it, and only with a sheet
/// that opened after the press.
fn press_error_may_have_acted(err: crate::ax::bindings::AXError) -> bool {
    use crate::ax::bindings::{
        kAXErrorActionUnsupported, kAXErrorAttributeUnsupported, kAXErrorFailure,
    };
    err == kAXErrorFailure
        || err == kAXErrorAttributeUnsupported
        || err == kAXErrorActionUnsupported
}

/// AX errors that AppKit apps can return when a dispatched press opens a
/// modal sheet over the target (#3835, #8432): the app either reports an
/// error after acting or fails to finish the AX reply while entering the
/// modal sheet (`kAXErrorCannotComplete`).
fn press_error_may_have_opened_sheet(err: crate::ax::bindings::AXError) -> bool {
    press_error_may_have_acted(err) || err == crate::ax::bindings::kAXErrorCannotComplete
}

/// Window-level lifecycle transition observed after an erroring AX press that
/// proves the press reached the app and changed modal state (#8432).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ErroringPressWindowOutcome {
    /// This window, the pressed one or the element's own sheet, disappeared
    /// from WindowServer.
    Closed(u32),
    /// An attached modal sheet opened over the pressed element, which was
    /// proven clear of sheets immediately before the press.
    OpenedSheet,
}

/// Whether WindowServer no longer has a record of a window.
///
/// A window that is merely hidden (an ordered-out panel, a minimized window, one
/// made fully transparent) still has a record, off screen or at alpha 0, and can
/// come back: reporting it closed would hide a dialog that is still there.
fn window_closed(window_id: u32) -> bool {
    crate::windows::describe_window(window_id).is_none()
}

/// Whether an erroring press closed one of the element's windows or, before
/// `timeout`, opened an attached modal sheet over the target. A window that was
/// already gone when the press ran (closed between the snapshot and the press)
/// did not transition because of the press, so a dead element's error is not
/// polled or reported as landed.
fn press_window_outcome(
    open_before_press: &[u32],
    mut is_open: impl FnMut(&u32) -> bool,
    mut sheet_blocks_target: impl FnMut() -> bool,
    timeout: std::time::Duration,
    poll: std::time::Duration,
) -> Option<ErroringPressWindowOutcome> {
    if open_before_press.is_empty() {
        return None;
    }
    desktop().poll(std::time::Instant::now() + timeout, poll, || {
        if let Some(closed) = open_before_press.iter().find(|id| !is_open(id)) {
            return Some(ErroringPressWindowOutcome::Closed(*closed));
        }
        sheet_blocks_target().then_some(ErroringPressWindowOutcome::OpenedSheet)
    })
}

/// Whether a toggle's value moving from `before` to `now` is what pressing it
/// does: a checkbox changes state; a radio button becomes selected (a radio
/// turning off was another radio's press).
fn toggle_press_shows(role: &str, before: &str, now: &str) -> bool {
    now != before && (role != "AXRadioButton" || now == "1")
}

/// Finder's AXOpen on a folder icon navigates the window, destroying the icon,
/// and returns -25205 although it ran. Count that error only when, before
/// `timeout`, the element no longer exists and the window title moved away
/// from `before`; return the new title. `wait` was armed for titles before the
/// action.
fn replaced_element_title(
    wait: &AxWait,
    err: crate::ax::bindings::AXError,
    before: &str,
    mut element_gone: impl FnMut() -> bool,
    mut window_title: impl FnMut() -> Option<String>,
    timeout: std::time::Duration,
) -> Option<String> {
    if err != crate::ax::bindings::kAXErrorAttributeUnsupported {
        return None;
    }
    wait.until(timeout, |_| {
        element_gone()
            .then(&mut window_title)?
            .filter(|now| now != before)
    })
}

/// The element's window and its title, read right before an AXOpen.
/// `element` must be a valid (retained) `AXUIElementRef`.
unsafe fn window_before_open(element: AXUIElementRef) -> Option<(Ax, String)> {
    let window = copy_element_attr(element, "AXWindow")?;
    // Short reads, here and in the wait after the action.
    window.set_timeout(0.1);
    let title = copy_string_attr(*window, "AXTitle")?;
    Some((window, title))
}

/// After AXOpen on `element` returned `err`: the window's new title when the
/// open replaced its own element (see `replaced_element_title`).
unsafe fn replaced_by_open(
    wait: &AxWait,
    element: AXUIElementRef,
    err: crate::ax::bindings::AXError,
    window: &Ax,
    before: &str,
) -> Option<String> {
    use crate::ax::bindings::AXUIElementSetMessagingTimeout;
    // Short reads keep the wait near its 800 ms budget; the element then gets
    // the walker's bound back.
    let _ = AXUIElementSetMessagingTimeout(element, 0.1);
    let now = replaced_element_title(
        wait,
        err,
        before,
        || crate::ax::bindings::element_destroyed(element),
        || copy_string_attr(**window, "AXTitle"),
        std::time::Duration::from_millis(800),
    );
    let _ = AXUIElementSetMessagingTimeout(element, crate::ax::tree::AX_MESSAGING_TIMEOUT_SECONDS);
    now
}

/// The value `read` returns when, before `timeout`, it satisfies `shows`,
/// settled there (after the app announced a new value, or for `stability`) and
/// one more read agrees on it. Some apps (Finder's toolbar view switcher) apply
/// a press and still return an AX error. `wait` was armed for values before it.
fn settled_value(
    wait: &AxWait,
    shows: impl Fn(&str) -> bool,
    mut read: impl FnMut() -> Option<String>,
    timeout: std::time::Duration,
    stability: std::time::Duration,
) -> Option<String> {
    let settled = wait.until_settled(timeout, stability, || read().filter(|now| shows(now)))?;
    (read().as_deref() == Some(settled.as_str())).then_some(settled)
}

fn pixel_activation_policy(
    button: &str,
    effective_foreground: bool,
    has_window: bool,
    route: PixelClickRoute,
) -> PixelActivationPolicy {
    if effective_foreground {
        PixelActivationPolicy::ForegroundAssist
    } else if button == "left" && has_window && route == PixelClickRoute::BackgroundPid {
        PixelActivationPolicy::AllowTargetWithoutRaise
    } else {
        PixelActivationPolicy::SuppressTarget
    }
}

/// Preserve the frontmost pid observed before a failed background PX hit-test
/// AX dispatch when the target is still frontmost on fallthrough to the raw
/// pixel path, so the pixel path restores the user's app instead of treating
/// the focus-stealing target as the prior frontmost app.
fn effective_prior_front(
    preserved_prior: Option<i32>,
    current_front: Option<i32>,
    target_pid: i32,
) -> Option<i32> {
    match preserved_prior {
        Some(prior) if prior != target_pid && current_front == Some(target_pid) => Some(prior),
        _ => current_front,
    }
}

/// Choose the `known_front` observation passed to `KeyFocus::suppressed_with_front`
/// on the raw pixel click path. After a failed AX hit-test dispatch, when
/// `restore_to` differs from `current_front`, or after `focus_without_raise`,
/// return `None` so `protect_with_front` reads the live frontmost pid instead
/// of treating a stale restore target as currently frontmost.
fn pixel_suppress_known_front(
    hit_test_attempted: bool,
    restore_to: Option<i32>,
    current_front: Option<i32>,
    known_front: Option<Option<i32>>,
    focus_without_raise: bool,
) -> Option<Option<i32>> {
    if hit_test_attempted || focus_without_raise || restore_to != current_front {
        None
    } else {
        known_front
    }
}

impl super::backend::Native {
    pub(super) async fn deliver_click(
        &self,
        input: cua_driver_core::os_backend::Input<Self, cua_driver_core::os_backend::Click>,
    ) -> ToolResult {
        use cua_driver_core::os_backend::{Click, Input};
        let Input {
            call,
            desktop,
            pid,
            window_id,
            element: resolved,
            point,
            action:
                Click {
                    button,
                    count,
                    modifiers,
                    action,
                    debug_image_out,
                    recorded: _,
                },
        } = input;
        let call_started = std::time::Instant::now();
        if desktop {
            let point = point.expect("desktop click requires a point");
            let mut timings = ClickTimings::default();
            let result = self
                .desktop_click(&call, point, &button, count, modifiers, &mut timings)
                .await
                .unwrap_or_else(|refusal| refusal);
            timings.total = elapsed_ms(call_started);
            log_click_timings(
                0,
                None,
                "desktop",
                true,
                result.is_error != Some(true),
                &timings,
            );
            return result;
        }

        let pid = pid as i32;
        let cursor_key = super::cursor_tools::resolve_cursor_key(&call);
        let (element_index, window_id, element_guard) = resolved.into_parts(window_id);
        let window_id = match super::native_window_id(window_id) {
            Ok(window_id) => window_id,
            Err(error) => return error,
        };
        if element_guard.is_none() {
            if let Err(error) = validate_click_action(&action, None) {
                return ToolResult::error(format!("click: {error}"));
            }
        }
        let delivery_mode = call.delivery;

        // PID-routed key transitions can look correct for one AX poll and then
        // collapse to a plain click once AppKit resolves the gesture. Refuse
        // that false-success path. The explicit foreground rung uses physical
        // HID modifier transitions under an exact-window activation guard.
        if !modifiers.is_empty() && (!delivery_mode.is_foreground() || window_id.is_none()) {
            return ToolResult::error(
                "click modifiers require delivery_mode:\"foreground\" and window_id on macOS; \
                 background PID-routed events cannot preserve live modifier-key state",
            )
            .with_structured(serde_json::json!({
                "code": "background_unavailable",
                "effect": "refused",
                "escalation": {
                    "recommended": "foreground",
                    "reason": "macOS modifier clicks require exact-window HID delivery so the target observes live modifier state"
                }
            }));
        }

        let prompt = call.prompt;
        if let (Some(idx), Some(wid), Some(element)) = (element_index, window_id, element_guard) {
            let click = ElementClick {
                pid,
                wid,
                idx,
                element,
                foreground: delivery_mode.is_foreground(),
                action: resolve_element_click_action(&button, action),
                button,
                count,
                modifiers: modifiers.clone(),
                cursor_key: cursor_key.clone(),
                prompt,
            };
            let state = self.state.clone();
            // The worker keeps the desktop lane and the retained element through
            // dispatch and handback, even if the async caller goes away.
            let element_started = std::time::Instant::now();
            let (aim, origin, snapshot) = match spawn_blocking(move || click.run(&state)).await {
                Ok(Ok(link)) => link,
                Ok(Err(done)) => {
                    let deliver = elapsed_ms(element_started);
                    let timings = ClickTimings {
                        deliver,
                        total: elapsed_ms(call_started),
                        ..ClickTimings::default()
                    };
                    log_click_timings(
                        pid,
                        Some(wid),
                        "element",
                        delivery_mode.is_foreground(),
                        done.is_error != Some(true),
                        &timings,
                    );
                    return done;
                }
                Err(e) => {
                    let timings = ClickTimings {
                        deliver: elapsed_ms(element_started),
                        total: elapsed_ms(call_started),
                        ..ClickTimings::default()
                    };
                    log_click_timings(
                        pid,
                        Some(wid),
                        "element",
                        delivery_mode.is_foreground(),
                        false,
                        &timings,
                    );
                    return ToolResult::error(format!("Task error: {e}"));
                }
            };
            let timings = ClickTimings {
                aim: elapsed_ms(element_started),
                ..ClickTimings::default()
            };
            let click = PixelClickRequest {
                pid,
                aim,
                action: "press".into(),
                button: "left".into(),
                count,
                modifiers,
                delivery_mode,
                cursor_key,
                prompt,
                element: Some(origin),
                snapshot,
            };
            return self
                .dispatch_pixel_click(click, "element_pixel", call_started, timings)
                .await;
        }

        let point = point.expect("a click has an element or a point");
        let aim_started = std::time::Instant::now();
        let mut timings = ClickTimings::default();
        let aimed = self.aim_at_pixel(&call, pid, window_id, point, debug_image_out, &mut timings);
        let (aim, snapshot) = match aimed.await {
            Ok(aimed) => aimed,
            Err(refusal) => {
                timings.aim = elapsed_ms(aim_started);
                timings.total = elapsed_ms(call_started);
                log_click_timings(
                    pid,
                    window_id,
                    "pixel",
                    delivery_mode.is_foreground(),
                    false,
                    &timings,
                );
                return refusal;
            }
        };
        timings.aim = elapsed_ms(aim_started);
        let click = PixelClickRequest {
            pid,
            aim,
            action,
            button,
            count,
            modifiers,
            delivery_mode,
            cursor_key,
            prompt,
            element: None,
            snapshot,
        };
        self.dispatch_pixel_click(click, "pixel", call_started, timings)
            .await
    }

    /// Click a point of the desktop screenshot, whatever window is there.
    ///
    /// The pixel an agent reads off the screenshot it was handed is the pixel
    /// that gets clicked. `get_desktop_state` captures the display at native
    /// pixels and may downsize it; everything below takes logical screen points.
    async fn desktop_click(
        &self,
        call: &cua_driver_core::call::Call,
        (shot_x, shot_y): (f64, f64),
        button: &str,
        count: usize,
        modifiers: Vec<String>,
        timings: &mut ClickTimings,
    ) -> Result<ToolResult, ToolResult> {
        let (x, y) = match call.capture_id.as_deref() {
            Some(capture_id) => {
                let bindings = &self.state.capture_bindings;
                bindings.admit_desktop_click(capture_id, call, shot_x, shot_y)?
            }
            None => super::desktop_screenshot_point(shot_x, shot_y),
        };
        let windows =
            super::desktop_pointer_guard::check_keeping_windows("click", call, vec![(x, y)])
                .await?;
        let cursors = &self.state.cursor_registry;
        let cursor_key = super::cursor_tools::resolve_cursor_key(call);
        let draws = Dispatch::draw_cursor();
        if draws {
            let overlay_started = std::time::Instant::now();
            cursors.aim(&cursor_key, x, y);
            timings.overlay = timings.overlay.saturating_add(elapsed_ms(overlay_started));
        }
        let deliver_started = std::time::Instant::now();
        let pointer = button_named(button).unwrap_or(PointerButton::Left);
        let prompt = call.prompt;
        let clicked = run_input("desktop-scope click", move || {
            // Desktop scope is explicitly foreground and vision-driven: post
            // at the global HID tap so WindowServer delivers to the window
            // actually visible at this point. PID-posting here would silently
            // turn the foreground contract back into background delivery.
            let modifiers: Vec<&str> = modifiers.iter().map(String::as_str).collect();
            crate::input::mouse::click_desktop_with_windows(
                prompt,
                (x, y),
                pointer,
                count,
                &modifiers,
                false,
                &|| Ok(()),
                windows.as_deref(),
            )
        })
        .await;
        timings.deliver = elapsed_ms(deliver_started);
        apps::invalidate_frontmost_pid_cache();
        clicked?;
        if draws {
            cursors.click(&cursor_key, x, y);
        }
        let button_label = match button {
            "right" => "right-click",
            "middle" => "middle-click",
            _ => "click",
        };
        Ok(ToolResult::text(format!(
            "✅ Sent screen-absolute {button_label} at desktop-pixel ({shot_x:.0},{shot_y:.0}) → \
             screen-point ({x:.0},{y:.0}) (desktop scope; not driver-verified)."
        ))
        .with_structured(serde_json::json!({
            "path": "cgevent_hid", "verified": false, "effect": "unverifiable"
        })))
    }

    /// Turn a point of the caller's screenshot into the point to click, and
    /// admit the click. The snapshot holds what was read about the window on
    /// the way: one lookup of its owner and frame serves every check, so none
    /// can independently recapture.
    async fn aim_at_pixel(
        &self,
        call: &cua_driver_core::call::Call,
        pid: i32,
        window_id: Option<u32>,
        (mut x, mut y): (f64, f64),
        debug_image_out: Option<String>,
        timings: &mut ClickTimings,
    ) -> Result<(Aim, ActionWindowSnapshot), ToolResult> {
        let invalid = |message: &str| {
            ToolResult::error(message)
                .with_structured(serde_json::json!({ "code": "invalid_arguments" }))
        };
        let capture_id = call.capture_id.as_deref();
        if capture_id.is_some() && debug_image_out.is_some() {
            return Err(invalid(
                "click.capture_id is incompatible with debug_image_out; pass coordinates from \
                 the exact source capture directly.",
            ));
        }
        // Drawn before any coordinate translation, so the crosshair shows the
        // received point in the space the caller was reasoning in.
        if let Some(path) = debug_image_out {
            let wid = window_id
                .ok_or_else(|| ToolResult::error("debug_image_out requires window_id."))?;
            // The resize the calling session sees in get_window_state.
            let max_dim = self
                .state
                .session_config
                .effective_max_image_dimension(call.session(), &self.state.config.read().unwrap());
            run_input("Not dispatching click: debug_image_out", move || {
                let png = crate::capture::screenshot_window_bytes(wid)?;
                let png = crate::capture::resize_png_if_needed(&png, max_dim)?;
                crate::capture::write_crosshair_png(&png, x, y, &path)
            })
            .await?;
        }
        if capture_id.is_none() {
            let ratio = super::screenshot_scale(&self.state, call, pid, window_id)?;
            x *= ratio;
            y *= ratio;
        }

        let mut snapshot = ActionWindowSnapshot::default();
        let Some(wid) = window_id else {
            if capture_id.is_some() {
                return Err(invalid(
                    "window capture_id requires the matching pid and window_id.",
                ));
            }
            return Ok((Aim::desktop(x, y), snapshot));
        };
        if wid == 0 {
            return Err(super::px_frame::refusal(
                &super::px_frame::PxFrameError::WindowNotFound { window_id: wid },
            ));
        }
        if call.delivery.is_foreground() {
            let px_started = std::time::Instant::now();
            let resolved = super::px_frame::resolve_or_refuse_with_info_and_source(pid, wid).await;
            timings.aim_px_frame = elapsed_ms(px_started);
            timings.aim_px_desc_source = Some("describe_window");
            let (frame, source, description) = resolved?;
            timings.aim_px_source = Some(source.as_str());
            snapshot.seed_window_description(description);
            if let Some(id) = capture_id {
                let bindings = &self.state.capture_bindings;
                (x, y) =
                    bindings.admit_window_click(id, call, pid, wid, frame.native_size, (x, y))?;
            }
            let (screen, local) = frame.to_screen(x, y);
            return Ok((Aim::in_window(wid, screen, local), snapshot));
        }

        let admit_point = |frame: &super::px_frame::WindowPxFrame| {
            let (ax_x, ax_y) = if let Some(id) = capture_id {
                self.state.capture_bindings.admit_window_click(
                    id,
                    call,
                    pid,
                    wid,
                    frame.native_size,
                    (x, y),
                )?
            } else {
                (x, y)
            };
            let (screen, local) = frame.to_screen(ax_x, ax_y);
            super::px_frame::refuse_outside("click", wid, local, &frame.bounds)?;
            Ok::<_, ToolResult>((screen, local))
        };

        // Path 1: observer-backed speculative fast path (zero `CGWindowList*`
        // IPC on hit). Requires a connected observer with `AXMoved`/`AXResized`
        // registered for `pid`, a fresh observer-backed `layer == 0` on-screen
        // opaque `WindowDescription`, cached/computed frame dimensions without
        // capture, and live `AXWindows` + batched `AXPosition`/`AXSize` match
        // within `0.5 pt` with unchanged epochs, observer generation, and cache
        // token. Any mismatch invalidates the entry and falls back to Path 2.
        let snap_before = desktop().snapshot();
        let candidate = if pid > 0 && snap_before.connected {
            crate::events::active_geometry_observer_generation(pid as u32).and_then(|obs_gen| {
                let (desc, token) = crate::windows::observer_backed_cached_window_description(
                    wid, pid as u32, obs_gen,
                )?;
                (desc.window_id == wid
                    && super::px_frame::cached_dimensions_eligible(&desc, false)
                    && super::px_frame::valid_window_info(&desc, Some(pid)))
                .then_some((desc, obs_gen, token))
            })
        } else {
            None
        };

        let mut prior_px_ms = 0u64;
        let mut prior_gate_ms = 0u64;
        let mut fallback_pre: Option<super::PreGatheredAx> = None;
        let mut prior_gate_err: Option<super::GateRunError> = None;
        let mut gate_budget_anchor: Option<std::time::Instant> = None;

        if let Some((desc, obs_gen, token)) = candidate {
            let spec_started = std::time::Instant::now();
            gate_budget_anchor = Some(spec_started);
            let spec_desc = desc.clone();
            let spec_run = super::run_gate_bounded(
                pid,
                super::GATE_HARD_DEADLINE,
                move |cancel, phase, saw_unresponsive| {
                    use std::sync::atomic::Ordering;
                    if cancel.load(Ordering::Acquire) {
                        return SpeculativeRun::Cancelled;
                    }
                    phase.store(
                        crate::ax::exact_target::GATE_PHASE_WINDOWSERVER,
                        Ordering::Release,
                    );
                    let frame_started = std::time::Instant::now();
                    let frame_res =
                        super::px_frame::try_resolve_frame_without_capture(wid, &spec_desc);
                    let frame_ms = elapsed_ms(frame_started);
                    let Ok(Some((frame, source))) = frame_res else {
                        return SpeculativeRun::FrameNeedsFallback { frame_ms };
                    };
                    if cancel.load(Ordering::Acquire) {
                        return SpeculativeRun::Cancelled;
                    }
                    // Anchor `coop_deadline` to `spec_started` (the same anchor
                    // as `GATE_HARD_DEADLINE`) so slow frame resolution cannot
                    // erode the 500 ms cooperative grace window.
                    let coop_deadline = speculative_coop_deadline(spec_started);
                    if std::time::Instant::now() >= coop_deadline {
                        return SpeculativeRun::FrameNeedsFallback { frame_ms };
                    }
                    let outcome = crate::ax::exact_target::gather_ax_background_facts_within(
                        pid,
                        wid,
                        None,
                        false,
                        false,
                        Some(coop_deadline),
                        Some(&cancel),
                        Some(&phase),
                        true,
                    );
                    if outcome.ax.app_unresponsive {
                        saw_unresponsive.store(true, Ordering::Release);
                    }
                    let after = desktop().snapshot();
                    let after_obs_gen =
                        crate::events::active_geometry_observer_generation(pid as u32);
                    let after_token = crate::windows::window_description_invalidation_token(wid);
                    SpeculativeRun::Evaluated {
                        frame_ms,
                        output: Box::new(SpeculativeWorkerOutput {
                            frame,
                            source,
                            started: spec_started,
                            outcome,
                            after_connected: after.connected,
                            after_epoch: after.epoch,
                            after_windows_epoch: after.windows_epoch,
                            after_obs_gen,
                            after_token,
                        }),
                    }
                },
            )
            .await;
            let spec_wall_ms = elapsed_ms(spec_started);
            match evaluate_speculative_run(
                spec_run,
                &desc.bounds,
                snap_before.epoch,
                snap_before.windows_epoch,
                obs_gen,
                token,
                spec_wall_ms,
            ) {
                SpeculativeDecision::Accepted {
                    frame,
                    source,
                    pre,
                    px_ms,
                    gate_ms,
                } => {
                    timings.aim_px_frame = px_ms;
                    timings.aim_gate = gate_ms;
                    timings.aim_px_source = Some(source.as_str());
                    timings.aim_px_desc_source = Some("observer_cache");
                    snapshot.seed_window_description(desc);
                    let (screen, local) = admit_point(&frame)?;
                    let gate_started = std::time::Instant::now();
                    let mut gate_telemetry = super::GateTelemetry::default();
                    let gate_res = super::gate_from_snapshot_with_ax(
                        &mut snapshot,
                        pid,
                        wid,
                        None,
                        BackgroundAction::WindowPointer,
                        false,
                        Some(*pre),
                        true,
                        gate_budget_anchor,
                        &mut gate_telemetry,
                    )
                    .await;
                    timings.aim_gate = timings.aim_gate.saturating_add(elapsed_ms(gate_started));
                    apply_gate_telemetry(timings, gate_telemetry);
                    gate_res?;
                    return Ok((Aim::in_window(wid, screen, local), snapshot));
                }
                SpeculativeDecision::Fallback {
                    px_ms,
                    gate_ms,
                    pre,
                    gate_err,
                } => {
                    crate::windows::invalidate_window_description(wid);
                    prior_px_ms = px_ms;
                    prior_gate_ms = gate_ms;
                    fallback_pre = pre.map(|p| *p);
                    prior_gate_err = gate_err;
                }
            }
        }

        // Path 2: targeted `describe_window(wid)` (never full
        // `on_screen_descriptions()`), overlapping with the target-app AX fact
        // gather only when `pid` is valid, the cache already records `pid` as
        // owning `wid`, and Path 1 did not already run/fail an AX gather.
        let anchor_coop_exhausted = gate_budget_anchor
            .is_some_and(|anchor| std::time::Instant::now() >= speculative_coop_deadline(anchor));
        let cached_owner_pid =
            if fallback_pre.is_some() || prior_gate_err.is_some() || anchor_coop_exhausted {
                None
            } else {
                crate::windows::cached_window_description(wid).map(|w| w.pid)
            };
        timings.aim_px_desc_source = Some("describe_window");
        let (aim_res, px_ms, ax_wait_ms) = run_with_optional_pregather(
            pid,
            cached_owner_pid,
            |cancel| {
                tokio::spawn(async move {
                    let now = std::time::Instant::now();
                    let started = gate_budget_anchor.map_or(now, |anchor| anchor.min(now));
                    let snap = desktop().snapshot();
                    let coop_deadline = started + super::GATE_COOPERATIVE_BUDGET;
                    let hard_budget =
                        (started + super::GATE_HARD_DEADLINE).saturating_duration_since(now);
                    super::run_gate_bounded_cancellable(
                        pid,
                        hard_budget,
                        cancel,
                        move |cancel, phase, saw_unresponsive| {
                            let outcome =
                                crate::ax::exact_target::gather_ax_background_facts_within(
                                    pid,
                                    wid,
                                    None,
                                    false,
                                    false,
                                    Some(coop_deadline),
                                    Some(&cancel),
                                    Some(&phase),
                                    false,
                                );
                            if outcome.ax.app_unresponsive {
                                saw_unresponsive.store(true, std::sync::atomic::Ordering::Release);
                            }
                            super::PreGatheredAx {
                                ax: outcome.ax,
                                focused_window: outcome.focused_window,
                                count_competing_keyboard: false,
                                connected: snap.connected,
                                epoch: snap.epoch,
                                windows_epoch: snap.windows_epoch,
                                started,
                                ipc_stop: outcome.ipc_stop,
                                lock_probe_timed_out: outcome.lock_probe_timed_out,
                                ax_ms: outcome.ax_ms,
                                lock_ms: outcome.lock_ms,
                            }
                        },
                    )
                    .await
                })
            },
            super::px_frame::resolve_or_refuse_with_info_and_source(pid, wid),
            |(frame, source, description)| {
                timings.aim_px_source = Some(source.as_str());
                snapshot.seed_window_description(description);
                let (screen, local) = admit_point(&frame)?;
                Ok(((screen, local), source))
            },
        )
        .await;
        timings.aim_px_frame = prior_px_ms.saturating_add(px_ms);
        timings.aim_gate = prior_gate_ms;
        let ((screen, local), px_source, ax_res) = aim_res?;
        if let Some(err) = prior_gate_err {
            timings.aim_gate_stop = Some(super::gate_run_error_stop(err));
            return Err(super::gate_run_error_to_refusal(pid, wid, err));
        }
        let candidate_pre = match ax_res {
            Some(Err(err)) => {
                timings.aim_gate = prior_gate_ms.saturating_add(ax_wait_ms);
                timings.aim_gate_stop = Some(super::gate_run_error_stop(err));
                return Err(super::gate_run_error_to_refusal(pid, wid, err));
            }
            Some(Ok(pre)) => Some(pre),
            None => fallback_pre,
        };
        let pregathered_ax = candidate_pre.and_then(|pre| {
            let snap = desktop().snapshot();
            usable_pregathered_ax(
                px_source,
                pre,
                snap.connected,
                snap.epoch,
                snap.windows_epoch,
            )
        });
        let gate_started = std::time::Instant::now();
        let mut gate_telemetry = super::GateTelemetry::default();
        let gate_res = super::gate_from_snapshot_with_ax(
            &mut snapshot,
            pid,
            wid,
            None,
            BackgroundAction::WindowPointer,
            false,
            pregathered_ax,
            false,
            gate_budget_anchor,
            &mut gate_telemetry,
        )
        .await;
        timings.aim_gate = prior_gate_ms
            .saturating_add(ax_wait_ms)
            .saturating_add(elapsed_ms(gate_started));
        apply_gate_telemetry(timings, gate_telemetry);
        gate_res?;
        Ok((Aim::in_window(wid, screen, local), snapshot))
    }

    /// Execute a resolved window- or screen-point click after coordinate
    /// translation and exact-target gating.
    /// Shared by `x, y` pixel clicks and token clicks on `AXLink` nodes that
    /// advertise no `AXPress`, so both paths use the same background
    /// focus-without-raise prologue, popup/occlusion refusals, foreground HID
    /// escalation, focus restoration, and honest unverifiable result contract.
    async fn dispatch_pixel_click(
        &self,
        req: PixelClickRequest,
        kind: &str,
        call_started: std::time::Instant,
        mut timings: ClickTimings,
    ) -> ToolResult {
        let pid = req.pid;
        let window_id = req.aim.window.map(|(wid, _)| wid);
        let foreground = req.delivery_mode.is_foreground() && window_id.is_some();
        let result = self
            .click_pixel(req, &mut timings)
            .await
            .unwrap_or_else(|refusal| refusal);
        timings.total = elapsed_ms(call_started);
        log_click_timings(
            pid,
            window_id,
            kind,
            foreground,
            result.is_error != Some(true),
            &timings,
        );
        result
    }

    async fn click_pixel(
        &self,
        req: PixelClickRequest,
        timings: &mut ClickTimings,
    ) -> Result<ToolResult, ToolResult> {
        let PixelClickRequest {
            pid,
            aim,
            action,
            button,
            count,
            modifiers,
            delivery_mode,
            cursor_key,
            prompt,
            element: origin,
            mut snapshot,
        } = req;
        let window_id = aim.window.map(|(wid, _)| wid);
        // A requested foreground click without a window id still degrades to
        // background, matching the existing contract and result label.
        let fg = delivery_mode.is_foreground() && window_id.is_some();
        let background_wid = window_id.filter(|_| !fg);
        let (x, y) = aim.screen;
        let cursors = &self.state.cursor_registry;
        let draws = Dispatch::draw_cursor();

        // Pin the overlay above the target window BEFORE animating so
        // the cursor is already sandwiched correctly while it glides in.
        // Both PX deliveries below (AX hit-test and routed events) share
        // this glide, so the cursor shows whichever one lands the click.
        let overlay_started = std::time::Instant::now();
        let pinned_window = if let Some(wid) = window_id.filter(|_| draws) {
            OVERLAY.send(&cursor_key, OverlayCommand::PinAbove(wid.into()));
            Some(wid)
        } else {
            None
        };
        timings.overlay = timings.overlay.saturating_add(elapsed_ms(overlay_started));

        let mut under_point = None;
        if let Some(wid) = background_wid {
            let menu_started = std::time::Instant::now();
            let context = button == "right";
            let checked = refuse_menu_at(&mut snapshot, pid, wid, (x, y), context).await;
            timings.menu_check = elapsed_ms(menu_started);
            under_point = checked?;
        }
        if draws {
            let overlay_started = std::time::Instant::now();
            cursors.aim(&cursor_key, x, y);
            timings.overlay = timings.overlay.saturating_add(elapsed_ms(overlay_started));
        }

        // A background PX action can still use an accessibility delivery
        // backend after resolving the requested screen point. This keeps
        // targeting (PX) orthogonal to delivery (AX) and avoids making an
        // AppKit window key merely to satisfy first-mouse rules. Web
        // content takes the routed pixel path instead (see
        // `hit_test_acts_on`).
        let mut before_press = None;
        if let Some(wid) = background_wid
            .filter(|_| should_run_px_hit_test(origin.is_some(), &button, count, &modifiers))
        {
            let hit_started = std::time::Instant::now();
            let focus_only = action == "focus";
            let pressed =
                press_under_point(&mut snapshot, pid, wid, (x, y), focus_only, under_point).await;
            timings.hit_test = elapsed_ms(hit_started);
            match pressed {
                Ok(result) => {
                    if draws {
                        cursors.click(&cursor_key, x, y);
                    }
                    return Ok(result);
                }
                Err(failed) if focus_only => {
                    let reason = match failed {
                        Some(failed) => format!("Background PX focus failed: {}", failed.error),
                        None => "Background PX focus is unavailable at the requested point".into(),
                    };
                    return Err(ToolResult::error(format!(
                        "{reason}. Use the field's element_token from get_window_state, or \
                         delivery_mode:\"foreground\" if the user allows it."
                    ))
                    .with_structured(serde_json::json!({ "code": "background_unavailable" })));
                }
                Err(failed) => before_press = failed.map(|failed| failed.prior_front),
            }
        }

        // The AX hit-test above presses a popup's own element when AX puts
        // it in this window (Chrome's omnibox rows). A routed event cannot.
        let popup_route_started = std::time::Instant::now();
        if let Some(wid) = background_wid {
            snapshot.invalidate_on_screen_if_epoch_changed();
            let windows = std::mem::take(snapshot.on_screen_mut());
            let checked =
                super::refuse_point_under_own_popup_with_windows(pid, wid, x, y, windows).await;
            match checked {
                Ok(windows) => *snapshot.on_screen_mut() = windows,
                Err(refusal) => {
                    timings.popup_and_route = elapsed_ms(popup_route_started);
                    return Err(refusal);
                }
            }
        }
        // Background delivery cannot satisfy a toolkit that reads the
        // hardware pointer; refuse before any activation or dispatch.
        let gesture = if button == "left" && modifiers.is_empty() {
            super::pixel_route::PointerGesture::LeftClick
        } else {
            super::pixel_route::PointerGesture::Other
        };
        let resolved_route =
            super::pixel_route::resolve(pid, fg, window_id, "mouse_click", gesture).await;
        timings.popup_and_route = elapsed_ms(popup_route_started);
        let route = resolved_route?;
        let activation_policy = pixel_activation_policy(&button, fg, window_id.is_some(), route);

        // A pixel click can land on a "Sign In" button that opens a sheet or a
        // Safari link that activates a new tab, so it is watched as an AX press is.
        // Run `prior_front()` and `WindowChangeDetector::snapshot_*` off the
        // Tokio async worker because both can issue synchronous WindowServer IPCs.
        let prefocus_started = std::time::Instant::now();
        let undo = cua_driver_core::desktop_state::UndoWatch::arm();
        let before_press_front = before_press.flatten();
        let prefocus_result = spawn_blocking(move || {
            let current_front = snapshot.prior_front();
            let known_front = snapshot.cached_front_process_pid();
            let prior_front = effective_prior_front(before_press_front, current_front, pid);
            let on_screen = snapshot.on_screen_mut();
            let watch = match activation_policy {
                PixelActivationPolicy::SuppressTarget => {
                    WindowChangeDetector::snapshot_with_windows(prior_front, on_screen)
                }
                PixelActivationPolicy::AllowTargetWithoutRaise => {
                    WindowChangeDetector::snapshot_allowing_activation_with_windows(
                        prior_front,
                        pid,
                        on_screen,
                    )
                }
                PixelActivationPolicy::ForegroundAssist => {
                    WindowChangeDetector::snapshot_without_suppression_with_windows(
                        prior_front,
                        on_screen,
                    )
                }
            };
            (snapshot, current_front, known_front, prior_front, watch)
        })
        .await;
        timings.prefocus = elapsed_ms(prefocus_started);
        let (mut snapshot, current_front, known_front, prior_front, watch) =
            prefocus_result.map_err(|e| ToolResult::error(format!("Task error: {e}")))?;

        // A raw click can open a menu (a popup drawn without AX, a canvas
        // context menu); keep the user's key focus if it does.
        let focus_enter_started = std::time::Instant::now();
        let key_focus = if fg || current_front == Some(pid) {
            None
        } else {
            let mut on_screen = std::mem::take(snapshot.on_screen_mut());
            match spawn_blocking(move || {
                let watch = crate::key_focus_guard::protect_with_front_windows(
                    pid,
                    known_front,
                    &mut on_screen,
                );
                (watch, on_screen)
            })
            .await
            {
                Ok((watch, on_screen)) => {
                    *snapshot.on_screen_mut() = on_screen;
                    watch
                }
                Err(_) => None,
            }
        };

        let known = KnownTarget {
            front: known_front,
            owner_verified: window_id
                .and_then(|wid| snapshot.cached_window_description(wid))
                .is_some_and(|window| window.pid == pid),
            focused_window: snapshot.cached_focused_window().map(|window| window.own),
            pinned_window,
        };
        let mut focus = None;
        if activation_policy == PixelActivationPolicy::AllowTargetWithoutRaise {
            if let Some(wid) = window_id {
                crate::windows::invalidate_window_description_cache();
                let on_screen = snapshot.on_screen().clone();
                let entered = BackgroundPixelFocus::enter(
                    undo,
                    (pid, wid),
                    prior_front,
                    known,
                    &cursor_key,
                    on_screen,
                );
                focus = match entered.await {
                    Ok(focus) => Some(focus),
                    Err(refusal) => {
                        timings.focus_enter = elapsed_ms(focus_enter_started);
                        restore_focus(None, key_focus).await;
                        return Err(refusal);
                    }
                };
            }
        }
        timings.focus_enter = elapsed_ms(focus_enter_started);
        let focus_without_raise = focus.as_ref().is_some_and(|focus| focus.without_raise);
        if focus_without_raise {
            // Focus-without-raise posted an activation record and slept to let
            // AppKit settle; drop the pre-activation snapshot. A no-op (when
            // the target window was already focused) preserves it.
            snapshot.invalidate_after_mutation();
        }

        // Pulse only after the activation settle so it visually coincides
        // with the real target click rather than the private focus prelude.
        if draws {
            cursors.click(&cursor_key, x, y);
        }

        let button_label = match (button.as_str(), count) {
            ("right", _) => "right-click",
            ("middle", _) => "middle-click",
            (_, 2) => "double-click",
            _ => "click",
        };
        let origin_label = origin.as_ref().map(|origin| origin.label.clone());
        let post = PixelPost {
            pid,
            aim,
            route,
            pointer: button_named(&button).unwrap_or(PointerButton::Left),
            count,
            modifiers,
            prompt,
            owner_verified: known.owner_verified,
            origin,
        };
        let stack = snapshot.on_screen().as_deref().map(stacked);
        let suppress_known_front = pixel_suppress_known_front(
            before_press.is_some(),
            prior_front,
            current_front,
            known_front,
            focus_without_raise,
        );
        let deliver_started = std::time::Instant::now();
        let result = KEY_FOCUS
            .suppressed_with_front(
                (activation_policy == PixelActivationPolicy::SuppressTarget).then_some(pid),
                prior_front,
                suppress_known_front,
                "click.pixel",
                stack,
                || {
                    spawn_blocking(move || {
                        crate::windows::invalidate_window_description_cache();
                        post.deliver()
                    })
                },
            )
            .await;
        timings.deliver = elapsed_ms(deliver_started);

        crate::windows::invalidate_window_description_cache();
        apps::invalidate_frontmost_pid_cache();
        let restore_started = std::time::Instant::now();
        restore_focus(focus, key_focus).await;
        timings.focus_restore = elapsed_ms(restore_started);
        crate::windows::invalidate_window_description_cache();
        let watch_started = std::time::Instant::now();
        let changes = watch.detect_async().await;
        timings.watch_detect = elapsed_ms(watch_started);
        apps::invalidate_frontmost_pid_cache();

        let result = result.map_err(|e| ToolResult::error(format!("Task error: {e}")))?;
        let (x, y) = result.map_err(|error| {
            let wid = window_id.unwrap_or_default();
            pixel_click_error(pid, wid, route, button_label, &error)
        })?;
        if (x, y) != aim.screen {
            let cursors = &self.state.cursor_registry;
            cursors.update_position(&cursor_key, x, y);
        }
        let target = if route == PixelClickRoute::ForegroundHid {
            format!("at screen-point ({x:.0},{y:.0}) for pid {pid}")
        } else {
            format!("to pid {pid}")
        };
        Ok(changes.result(
            format_pixel_click_message(button_label, &target, origin_label.as_deref(), route),
            serde_json::json!({
                "path": super::pixel_route::path_label(route),
                "verified": false,
                "effect": "unverifiable",
                "focus_without_raise": focus_without_raise
            }),
        ))
    }
}

/// Hand the user's frontmost app, key window and key focus back after a pixel
/// click.
async fn restore_focus(
    focus: Option<BackgroundPixelFocus>,
    key_focus: Option<crate::focus::undo::OrderWatch>,
) {
    if focus.is_none() && key_focus.is_none() {
        return;
    }
    let _ = spawn_blocking(move || {
        let observed_front = focus.and_then(BackgroundPixelFocus::restore_blocking);
        if let Some(watch) = key_focus {
            watch.finish_with_observed_front(observed_front);
        }
    })
    .await;
}

fn pixel_click_error(
    pid: i32,
    wid: u32,
    route: PixelClickRoute,
    button_label: &str,
    error: &anyhow::Error,
) -> ToolResult {
    let foreground = route == PixelClickRoute::ForegroundHid;
    click_refusal(pid, wid, foreground, error).unwrap_or_else(|| {
        if foreground {
            super::pixel_route::foreground_unavailable(button_label, wid, &error.to_string())
        } else {
            ToolResult::error(format!("{button_label} failed: {error}"))
        }
    })
}

/// The link that a pixel click was resolved from.
struct PixelElementOrigin {
    element: RetainedElement,
    label: String,
}

struct PixelClickRequest {
    pid: i32,
    /// Its window is the target, when the call names one.
    aim: Aim,
    action: String,
    button: String,
    count: usize,
    modifiers: Vec<String>,
    delivery_mode: super::DeliveryMode,
    cursor_key: String,
    prompt: PromptInput,
    element: Option<PixelElementOrigin>,
    snapshot: ActionWindowSnapshot,
}

/// A pixel click ready to post on the blocking pool.
struct PixelPost {
    pid: i32,
    aim: Aim,
    route: PixelClickRoute,
    pointer: PointerButton,
    count: usize,
    modifiers: Vec<String>,
    prompt: PromptInput,
    owner_verified: bool,
    origin: Option<PixelElementOrigin>,
}

impl PixelPost {
    /// The point to click now. A link can move until the click, so its point is
    /// resolved again right before it.
    fn prepare(&self, after_activation: bool) -> anyhow::Result<Aim> {
        let Some(PixelElementOrigin { element, label }) = &self.origin else {
            return Ok(self.aim);
        };
        Dispatch::current().check()?;
        ensure_observed_identity(element)?;
        ensure_sheet_target(element)?;
        ensure_enabled(self.pid, element.as_ptr(), "AXPress", after_activation)?;
        let (wid, _) = self
            .aim
            .window
            .ok_or(LinkPointRefusal::WindowNotFound { window_id: 0 })?;
        let raw = element.as_ptr() as AXUIElementRef;
        Ok(unsafe {
            let center = crate::ax::bindings::element_screen_center(raw);
            resolve_live_link_point(raw, label, wid, center)
        }?)
    }

    /// Posts the click and returns the screen point clicked.
    fn deliver(self) -> anyhow::Result<(f64, f64)> {
        let Self {
            pid,
            route,
            pointer,
            count,
            prompt,
            ..
        } = self;
        // Foreground rung: front the exact window → HID click → restore the
        // prior front process. The HID tap has no pid addressing, so activation
        // must be proven (the window is AX-focused) or no input is sent.
        if let (PixelClickRoute::ForegroundHid, Some((wid, _))) = (route, self.aim.window) {
            let clicked = std::cell::Cell::new(self.aim.screen);
            let prepare = || self.prepare(true).map(|aim| clicked.set(aim.screen));
            let click = || {
                let modifiers: Vec<&str> = self.modifiers.iter().map(String::as_str).collect();
                // The pointer stays at the target, as on Windows and X11, so apps
                // that read the pointer when handling the event see it.
                let unchecked = || Ok(());
                let point = clicked.get();
                click_desktop(prompt, point, pointer, count, &modifiers, false, &unchecked)
            };
            if self.owner_verified {
                crate::input::skylight::with_foreground_hid_activation_prepared_verified_owner(
                    pid, wid, prepare, click,
                )?;
            } else {
                crate::input::skylight::with_foreground_hid_activation_prepared(
                    pid, wid, prepare, click,
                )?;
            }
            return Ok(clicked.get());
        }
        let aim = self.prepare(false)?;
        let delivery = match (route, aim.window) {
            (PixelClickRoute::BackgroundAppKitActivated, Some((wid, local))) => {
                use crate::input::appkit_activation::{click, hold_active};
                let height = crate::windows::window_bounds_by_id(wid)
                    .map(|bounds| bounds.height)
                    .ok_or_else(|| anyhow::anyhow!("window {wid} has no frame to click in"))?;
                let _lease = hold_active(pid, wid).map_err(|reason| anyhow::anyhow!(reason))?;
                click(pid, wid, aim.screen, local, height, count)?;
                return Ok(aim.screen);
            }
            (PixelClickRoute::BackgroundJavaAwt, _) => PidClick::JavaAwt,
            _ => PidClick::Background,
        };
        click_pid(pid, aim, pointer, count, delivery, &|| true)?;
        Ok(aim.screen)
    }
}

/// The element of `window_id` at a screen point. The pid-scoped hit-test can
/// resolve an element from a same-process sibling that overlaps the point, so
/// one without proven ancestry in the window does not count.
fn element_at(pid: i32, window_id: u32, (x, y): (f64, f64)) -> Option<Ax> {
    unsafe {
        element_at_screen_position(pid, x, y).filter(|element| {
            crate::ax::exact_target::element_window_id(**element)
                .is_some_and(|window| window.is(window_id))
        })
    }
}

/// Refuse a background pixel click that opens a popup's menu or a context menu
/// and so raises its window (see [`ElementClick::run`]). Returns the element
/// read at the point, or `None` when it must be read again.
async fn refuse_menu_at(
    snapshot: &mut ActionWindowSnapshot,
    pid: i32,
    wid: u32,
    point: (f64, f64),
    context: bool,
) -> Result<Option<Option<Ax>>, ToolResult> {
    snapshot.invalidate_on_screen_if_epoch_changed();
    let mut windows = std::mem::take(snapshot.on_screen_mut());
    let read = spawn_blocking(move || {
        let mut waited = false;
        let hit = element_at(pid, wid, point);
        let refusal = hit.as_ref().and_then(|element| {
            let role = unsafe { copy_string_attr(**element, "AXRole") }.unwrap_or_default();
            super::menu_raise::background_menu_refusal(
                (pid, wid),
                None,
                **element,
                &role,
                context,
                &mut windows,
                &mut waited,
            )
        });
        (refusal, hit, windows, waited)
    })
    .await;
    match read {
        Ok((Some(refusal), ..)) => Err(refusal),
        Ok((None, hit, windows, false)) => {
            *snapshot.on_screen_mut() = windows;
            Ok(Some(hit))
        }
        Ok(_) | Err(_) => {
            snapshot.invalidate_after_mutation();
            Ok(None)
        }
    }
}

/// An AX press of the element under a pixel click that did not land. It may have
/// moved the focus from `prior_front`.
struct FailedPress {
    prior_front: Option<i32>,
    error: String,
}

/// Press (or focus) the element under a background pixel click through AX, when
/// it takes one. `under_point` is the element there, when already read.
/// `Err(None)`: nothing at the point takes a press, and nothing was sent.
async fn press_under_point(
    snapshot: &mut ActionWindowSnapshot,
    pid: i32,
    wid: u32,
    point: (f64, f64),
    focus_only: bool,
    under_point: Option<Option<Ax>>,
) -> Result<ToolResult, Option<FailedPress>> {
    let resolved = spawn_blocking(move || {
        let element = under_point.unwrap_or_else(|| element_at(pid, wid, point))?;
        resolve_hit_test_target(element, focus_only)
    })
    .await;
    // The read is strictly read-only: a miss keeps the snapshot.
    let Ok(Some(target)) = resolved else {
        return Err(None);
    };
    // An AXPress or AXFocused write can make a background app self-activate or
    // open a window, so it is guarded and watched like a token press.
    crate::windows::invalidate_window_description_cache();
    let prior_front = snapshot.prior_front();
    let watch_page = watches_page_after_press();
    let (pressed, changes) = run_guarded(
        Some(pid),
        prior_front,
        "click.px_hit_test",
        snapshot.on_screen_mut(),
        move || {
            Ok(dispatch_hit_test_target(
                pid, target, focus_only, watch_page,
            ))
        },
    )
    .await;
    // The attempt may have changed windows or focus.
    crate::windows::invalidate_window_description_cache();
    snapshot.invalidate_after_mutation();
    let error = match pressed {
        Ok(Some(press)) => return Ok(hit_test_press_result(&press, focus_only, &changes)),
        Ok(None) => "the element did not take the accessibility action".to_owned(),
        Err(error) => error.to_string(),
    };
    Err(Some(FailedPress { prior_front, error }))
}

// ── AX click implementation (blocking) ───────────────────────────────────────

/// Actionable AX target resolved by the read-only background PX hit-test probe.
enum HitTestTarget {
    /// An item of an open web popup pressed via AX instead of a routed pixel
    /// click (#7696).
    WebPopupItem { item: Ax, role: String },
    /// A native element that accepts `AXPress` (or `AXFocused` when
    /// `focus_only` is set).
    Element(Ax),
}

/// What a background PX click presses on `hit`, the element at its point, or
/// `None` when the routed pixel click takes over. Reads only.
fn resolve_hit_test_target(hit: Ax, focus_only: bool) -> Option<HitTestTarget> {
    let element = *hit;
    // An item of an open web popup takes an AXPress: the
    // routed click would close the popup first (#7696).
    let web_path = (!focus_only)
        .then(|| unsafe { crate::ax::web_popup::WebPath::read(element) })
        .flatten();
    if let Some((item, role)) = web_path.as_ref().and_then(|path| path.popup_item()) {
        return Some(HitTestTarget::WebPopupItem {
            item: item.clone(),
            role: role.to_owned(),
        });
    }
    hit_test_acts_on(
        focus_only,
        || web_path.is_some() || unsafe { in_web_area(element) },
        || unsafe { crate::ax::bindings::copy_action_names(element) },
    )
    .then_some(HitTestTarget::Element(hit))
}

/// Dispatch the AX mutation for a resolved background PX hit-test target.
/// `None` when the element did not take it.
fn dispatch_hit_test_target(
    pid: i32,
    target: HitTestTarget,
    focus_only: bool,
    watch_page: bool,
) -> Option<HitTestPress> {
    match target {
        HitTestTarget::WebPopupItem { item, role } => {
            let page = match watch_page.then(|| sheet_target(&item)).flatten() {
                Some(SheetTarget::Clear(host)) => host.web_window.and_then(|window| {
                    crate::ax::web_effect::PageProbe::before_press(pid, &role, window)
                }),
                _ => None,
            };
            let pressed_at = std::time::Instant::now();
            if unsafe { perform_action(*item, "AXPress") } != kAXErrorSuccess {
                return None;
            }
            let unchanged = page.is_some_and(|page| {
                page.settle(pressed_at) == crate::ax::web_effect::PageChange::Unchanged
            });
            Some(HitTestPress::WebPopupItem { role, unchanged })
        }
        HitTestTarget::Element(element) => {
            let delivered = if focus_only {
                crate::input::ax_actions::focus_element(*element as usize).is_ok()
            } else {
                unsafe { perform_action(*element, "AXPress") == kAXErrorSuccess }
            };
            delivered.then_some(HitTestPress::Acted)
        }
    }
}

/// Format the tool result for a completed background PX hit-test AX action,
/// propagating observed window and foreground changes identically to the
/// element-token AX path.
fn hit_test_press_result(
    outcome: &HitTestPress,
    focus_only: bool,
    changes: &crate::window_change_detector::Changes,
) -> ToolResult {
    let (mut text, suspicion) = match outcome {
        HitTestPress::Acted => {
            let label = if focus_only { "focused" } else { "pressed" };
            (
                format!("✅ PX hit-test {label} the background element via AX."),
                None,
            )
        }
        HitTestPress::WebPopupItem { role, unchanged } => {
            let suspicion = unchanged.then_some(NoopSuspicion::BackgroundWebUnchanged);
            let mut text = format!(
                "PX hit-test pressed the {role} under the point via AX: it is an \
                 item of an open web popup, which a background pointer click \
                 would close without choosing."
            );
            if suspicion.is_some() && changes.new_windows.is_empty() {
                text.push_str(BACKGROUND_WEB_NOOP_NOTE);
            }
            (text, suspicion)
        }
    };
    text.push_str(&changes.result_suffix());
    ToolResult::text(text).with_structured(ax_click_structured("ax", false, suspicion, changes))
}

/// What the background PX hit-test did with the element under the point.
enum HitTestPress {
    /// Pressed or focused the element under the point.
    Acted,
    /// Pressed an item of an open web popup in place of the pixel click
    /// (#7696). `unchanged`: the browser window read the same through the
    /// settle window after the press.
    WebPopupItem { role: String, unchanged: bool },
}

/// Why the driver suspects an AX press did nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoopSuspicion {
    /// The element does not advertise the action, and
    /// `AXUIElementPerformAction` returns success regardless.
    UnadvertisedAction,
    /// A background press on web content left the browser window unchanged
    /// through the settle window. Pages that act only for a focused document
    /// (`document.hasFocus()`) ignore it; foreground delivery reaches them
    /// (#4243).
    BackgroundWebUnchanged,
}

/// One retained target for admission, optional activation and delivery.
/// All native calls run on one worker under the same Dispatch.
struct ElementClick {
    pid: i32,
    wid: u32,
    idx: usize,
    element: RetainedElement,
    action: String,
    button: String,
    foreground: bool,
    count: usize,
    prompt: PromptInput,
    modifiers: Vec<String>,
    cursor_key: String,
}

/// Refuse a disabled element. The activation settles first when the click just
/// fronted its window.
fn ensure_enabled(
    pid: i32,
    element: usize,
    action: &str,
    after_activation: bool,
) -> anyhow::Result<()> {
    if after_activation {
        crate::input::ax_actions::ensure_ax_action_enabled_after_activation(pid, element, action)
    } else {
        crate::input::ax_actions::ensure_ax_action_enabled(element, action)
    }
}

fn element_pointer_gesture(button: &str, count: usize, actions: &[String]) -> Option<&'static str> {
    match (button, count) {
        ("middle", _) => Some("middle-click"),
        ("left", 2) if !actions.iter().any(|action| action == "AXOpen") => Some("double-click"),
        ("left", 3) => Some("triple-click"),
        _ => None,
    }
}

impl ElementClick {
    /// `Err` is the finished click. `Ok` hands the live point of a link that has
    /// no AXPress to the pixel path along with any request-scoped snapshot.
    fn run(
        mut self,
        state: &ToolState,
    ) -> Result<(Aim, PixelElementOrigin, ActionWindowSnapshot), ToolResult> {
        let (pid, wid, idx) = (self.pid, self.wid, self.idx);
        let ptr = self.element.as_ptr();
        let element = ptr as AXUIElementRef;
        let Some(target) = self.element.click_target() else {
            return Err(StaleTarget::IdentityChanged.refusal());
        };
        // Pick one actuator from the retained target.
        // A failed AXOpen never retries through a differently gated pointer.
        let pointer = element_pointer_gesture(&self.button, self.count, &target.actions);
        if self.count == 2 && pointer.is_none() {
            self.action = "open".into();
        }
        let gate_action = if pointer.is_some() {
            BackgroundAction::WindowPointer
        } else {
            BackgroundAction::AxSemantic
        };
        let decide_window = |window_id, action| {
            super::decide_background_window(pid, window_id, Some(ptr), action, false, None)
        };
        let mut gate = if self.foreground {
            None
        } else {
            Some(decide_window(wid, gate_action)?)
        };
        let center = target
            .frame
            .and_then(crate::ax::bindings::finite_screen_center);
        validate_click_action(&self.action, Some(&target.actions))
            .map_err(|error| ToolResult::error(format!("click: {error}")))?;
        let route_link_to_pixel = should_route_link_click_to_pixel(
            &self.action,
            &self.button,
            &target.identity.role,
            &target.actions,
            target.actions_confirmed,
        );
        // Foreground activation is itself a side effect, and pixel-routed link
        // clicks bypass `perform_ax_click`'s write-time sheet check. Other
        // routes check for a sheet at the first actual write.
        let in_web_content = (self.foreground || route_link_to_pixel)
            && ensure_sheet_target(&self.element)
                .map_err(|_| StaleTarget::SheetBlocked.refusal())?
                .web_window
                .is_some();
        let mut windows = crate::windows::OnScreenWindows::default();
        if !self.foreground && matches!(self.action.as_str(), "press" | "show_menu") {
            let mut waited = false;
            if let Some(refusal) = super::menu_raise::background_menu_refusal(
                (pid, wid),
                Some(idx),
                element,
                &target.identity.role,
                self.action == "show_menu",
                &mut windows,
                &mut waited,
            ) {
                return Err(refusal);
            }
            if waited {
                gate = None;
                windows.clear();
            }
        }
        if route_link_to_pixel {
            let identity = target.identity;
            let label = format_element_origin_label(
                idx,
                &identity.role,
                identity.title.as_deref(),
                identity.description.as_deref(),
            );
            let target_wid = pixel_target_window_id(wid, unsafe {
                crate::ax::exact_target::element_window_id(element)
            });
            let covered = target_wid == wid
                && gate.as_ref().is_some_and(|gate| {
                    gate_covers_pointer(gate, pid, wid, desktop().snapshot().epoch)
                });
            if center.is_some() && !self.foreground && !covered {
                let decided = decide_window(target_wid, BackgroundAction::WindowPointer)?;
                if decided.retried {
                    windows.clear();
                }
                gate = Some(decided);
            }
            if center.is_some()
                && (!self.foreground || apps::frontmost_pid() == Some(pid))
                && (crate::ax::actions::has_any(&target.actions) || in_web_content)
            {
                ensure_enabled(pid, ptr, "AXPress", false)
                    .map_err(|error| self.error(error, "AX action"))?;
            }
            Dispatch::current()
                .check()
                .map_err(|error| self.error(error, "AX action"))?;
            let aim = unsafe { resolve_live_link_point(element, &label, target_wid, center) }
                .map_err(|refusal| refusal.to_tool_result())?;
            let mut snapshot = ActionWindowSnapshot::default();
            if let Some(gate) = gate {
                if let Some(window) = gate.window {
                    snapshot.seed_window_description(window);
                }
                snapshot.seed_focused_window(gate.focused_window, gate.gate_epoch);
            }
            snapshot.seed_on_screen(windows);
            let element = self.element;
            return Ok((aim, PixelElementOrigin { element, label }, snapshot));
        }
        if pointer.is_some() && self.foreground && apps::frontmost_pid() == Some(pid) {
            // Only a refusal ends the click here: activation can enable the
            // control, and delivery checks again.
            let refusal = ensure_enabled(pid, ptr, "click", false)
                .err()
                .and_then(|error| click_refusal(pid, wid, true, &error));
            if let Some(refusal) = refusal {
                return Err(refusal);
            }
        }

        if let Some(center) = center.filter(|_| !self.cursor_key.is_empty()) {
            OVERLAY.send(&self.cursor_key, OverlayCommand::PinAbove(wid.into()));
            state
                .cursor_registry
                .aim(&self.cursor_key, center.0, center.1);
        }
        // What the gate read is reused only when it was read at once.
        let gate = gate.filter(|gate| !gate.retried);
        if let Some(gesture) = pointer {
            let Some(center) = center else {
                return Err(ToolResult::error(
                    "Cannot resolve the element centre for a pointer click. Pass x and y directly.",
                ));
            };
            let bounds = gate
                .and_then(|gate| gate.window)
                .map(|window| window.bounds);
            return Err(match self.pointer_click(center, bounds) {
                Ok(delivery) => {
                    let cursors = &state.cursor_registry;
                    cursors.click(&self.cursor_key, center.0, center.1);
                    element_pointer_result(pid, idx, gesture, delivery)
                }
                Err(error) => self.error(error, gesture),
            });
        }

        let window_verified_open_at = gate
            .filter(|gate| gate.window.is_some())
            .map(|gate| gate.gate_windows_epoch);
        Err(self.press(target, windows, window_verified_open_at))
    }

    /// Perform the AX action and report what it changed.
    fn press(
        &self,
        target: ClickTarget<'_>,
        mut windows: crate::windows::OnScreenWindows,
        window_verified_open_at: Option<u64>,
    ) -> ToolResult {
        let prior = KEY_FOCUS.prior();
        let snapshot = if self.foreground {
            WindowChangeDetector::snapshot_without_suppression(prior)
        } else {
            WindowChangeDetector::snapshot_with_windows(prior, &mut windows)
        };
        let guard = (!self.foreground).then(|| {
            let stack = windows.as_deref().map(stacked);
            KEY_FOCUS.guard(self.pid, prior, "click.AXPress", stack.as_ref())
        });
        drop(windows);
        let result =
            self.dispatch(target, prior, window_verified_open_at)
                .map(|(outcome, fronted)| {
                    let suspicion = outcome.noop_suspicion();
                    (outcome, suspicion, fronted)
                });
        if let Some(guard) = guard {
            guard.finish();
        }
        apps::invalidate_frontmost_pid_cache();
        let acted_at = std::time::Instant::now();
        let changes = snapshot.detect();
        apps::invalidate_frontmost_pid_cache();
        let (outcome, suspicion, fronted) = match result {
            Ok(pressed) => pressed,
            Err(error) => return self.error(error, "AX action"),
        };
        // For text inputs in web content, wait for the page to move
        // DOM focus onto the field. The wait ends as soon as AX
        // reports the field focused and stable, and is capped by
        // `CUA_DRIVER_WEBKIT_SETTLE_MS` (default 800, the old fixed
        // wait). The window watch above already used part of it.
        if outcome.needs_webkit_delay {
            let total = cua_driver_core::pacing::webkit_settle_cap();
            if !total.is_zero() {
                wait_for_web_focus(
                    self.pid,
                    &self.element,
                    total.saturating_sub(acted_at.elapsed()),
                );
            }
        }
        let mut text = outcome.summary;
        if suspicion == Some(NoopSuspicion::BackgroundWebUnchanged)
            && changes.new_windows.is_empty()
        {
            text.push_str(BACKGROUND_WEB_NOOP_NOTE);
        }
        text.push_str(&changes.result_suffix());
        let path = match (outcome.via_pixel, fronted) {
            (true, true) => "cgevent_fg",
            (true, false) => "cgevent",
            (false, true) => "ax_fg",
            (false, false) => "ax",
        };
        ToolResult::text(text).with_structured(ax_click_structured(
            path,
            outcome.verified,
            suspicion,
            &changes,
        ))
    }

    fn error(&self, error: anyhow::Error, action: &str) -> ToolResult {
        click_refusal(self.pid, self.wid, self.foreground, &error)
            .unwrap_or_else(|| ToolResult::error(format!("{action} failed: {error}")))
    }

    /// Click the element's centre. `known_bounds` is its window's frame, when
    /// already read.
    fn pointer_click(
        &self,
        center: (f64, f64),
        known_bounds: Option<crate::windows::WindowBounds>,
    ) -> anyhow::Result<ElementPointerDelivery> {
        let (pid, wid, foreground, prompt) = (self.pid, self.wid, self.foreground, self.prompt);
        Dispatch::current().check()?;
        let button = button_named(&self.button).unwrap_or(PointerButton::Left);
        // AppKit hit-tests the window-local stamp, so an unrouted
        // post never reaches the control (CUA-3797). Same as the
        // pixel path.
        let routed_click = || {
            let bounds = known_bounds
                .or_else(|| crate::windows::window_bounds_by_id(wid))
                .ok_or_else(|| anyhow::anyhow!("cannot resolve bounds for window_id {wid}"))?;
            let aim = Aim::over(wid, center, &bounds);
            let delivery = PidClick::routed(foreground);
            click_pid(pid, aim, button, self.count, delivery, &|| true).map(drop)
        };
        // Re-read after any activation: the early read skips a
        // foreground call into a background app.
        let prepare = || {
            Dispatch::current().check()?;
            if foreground {
                ensure_observed_identity(&self.element)?;
            }
            ensure_sheet_target(&self.element)?;
            ensure_enabled(self.pid, self.element.as_ptr(), "click", foreground)
        };
        if !foreground {
            prepare()?;
            return routed_click().map(|()| ElementPointerDelivery::BackgroundCgEvent);
        }
        if !self.modifiers.is_empty() {
            let modifiers: Vec<&str> = self.modifiers.iter().map(String::as_str).collect();
            let click = || {
                let unchecked = || Ok(());
                click_desktop(
                    prompt, center, button, self.count, &modifiers, true, &unchecked,
                )
            };
            crate::input::skylight::with_foreground_hid_activation_prepared(
                pid, wid, prepare, click,
            )?;
            return Ok(ElementPointerDelivery::ForegroundHid);
        }
        // The helper's bool reports its SPI path, not whether the target's
        // focus was observed.
        let assisted = crate::input::skylight::with_foreground_assist_prepared(
            pid,
            wid,
            prepare,
            routed_click,
        )?;
        Ok(if assisted {
            ElementPointerDelivery::ForegroundAssistedCgEvent
        } else {
            ElementPointerDelivery::BackgroundCgEvent
        })
    }

    fn dispatch(
        &self,
        target: ClickTarget<'_>,
        prior: Option<i32>,
        window_verified_open_at: Option<u64>,
    ) -> anyhow::Result<(AxClickOutcome, bool)> {
        Dispatch::current().check()?;
        if !self.foreground {
            let target = if target.epoch == desktop().snapshot().epoch {
                target
            } else {
                self.element
                    .click_target()
                    .ok_or(StaleTarget::IdentityChanged)?
            };
            return perform_ax_click(self, target, prior, window_verified_open_at)
                .map(|outcome| (outcome, false));
        }

        // Activation can change enabled state, identity and the actions
        // offered by the control. Prepare before the exact-focus check.
        let prepare = || ensure_enabled(self.pid, self.element.as_ptr(), &self.action, true);
        let mut outcome = None;
        let action = || {
            let refreshed = self
                .element
                .click_target()
                .ok_or(StaleTarget::IdentityChanged)?;
            outcome = Some(perform_ax_click(self, refreshed, prior, None)?);
            // AXPerformAction is synchronous. The activation worker owns
            // the menu-aware, bounded handback to the previous window.
            Ok(())
        };
        let fronted = if self.modifiers.is_empty() {
            crate::input::skylight::with_foreground_assist_prepared(
                self.pid, self.wid, prepare, action,
            )?
        } else {
            crate::input::skylight::with_foreground_hid_activation_prepared(
                self.pid, self.wid, prepare, action,
            )?;
            true
        };
        Ok((
            outcome.ok_or_else(|| anyhow::anyhow!("foreground AX click did not execute"))?,
            fronted,
        ))
    }

    /// A pixel route needs fresh capture geometry and stricter admission.
    /// Never run either on the advertised AXPress path.
    fn pixel_target(&self, center: (f64, f64)) -> Option<Aim> {
        let frame = super::px_frame::resolve_window_px_frame(self.wid).ok()?;
        if !self.foreground {
            let action = BackgroundAction::WindowPointer;
            let element = Some(self.element.as_ptr());
            super::decide_background_window(self.pid, self.wid, element, action, false, None)
                .ok()?;
        }
        Dispatch::current().check().ok()?;
        ensure_observed_identity(&self.element).ok()?;
        ensure_sheet_target(&self.element).ok()?;
        Some(Aim::over(self.wid, center, &frame.bounds))
    }
}

/// What a dispatched AX click did, as far as the driver can tell.
#[derive(Default)]
struct AxClickOutcome {
    summary: String,
    needs_webkit_delay: bool,
    /// Set when the element did not advertise the action.
    unadvertised: bool,
    verified: bool,
    /// Delivered as a pointer click.
    via_pixel: bool,
    /// The browser window of a background web press, read just before it, and
    /// when it was pressed.
    page: Option<(crate::ax::web_effect::PageProbe, std::time::Instant)>,
}

impl AxClickOutcome {
    fn verified(summary: String, via_pixel: bool) -> Self {
        Self {
            summary,
            verified: true,
            via_pixel,
            ..Self::default()
        }
    }

    /// Watch the page of a background web press (blocking), and name the
    /// suspected no-op, if any.
    fn noop_suspicion(&self) -> Option<NoopSuspicion> {
        if self.verified {
            return None;
        }
        if self.unadvertised {
            return Some(NoopSuspicion::UnadvertisedAction);
        }
        let (page, pressed_at) = self.page.as_ref()?;
        (page.settle(*pressed_at) == crate::ax::web_effect::PageChange::Unchanged)
            .then_some(NoopSuspicion::BackgroundWebUnchanged)
    }
}

/// Whether a background AXPress needs its window to be the app's key window.
///
/// A toolbar or format-bar control in a native app sends its action to the
/// first responder through the key window (TextEdit's Bold checkbox applies
/// the trait to the text view that way). With the app behind the user's
/// window nothing is key, so the press flips the control but the document
/// does not change. Browsers and Electron shells run page content in their own
/// process and take no part in this.
fn press_needs_key_window(
    action: &str,
    front_pid: Option<i32>,
    pid: i32,
    native: impl FnOnce() -> bool,
) -> bool {
    action == "AXPress" && front_pid != Some(pid) && native()
}

/// Make the target window AppKit-key without raising it, activating the app
/// or taking key status from the user's window (the focus record only, as the
/// background pixel click does), and wait until the app took it. Nothing is
/// sent or awaited while the window still is as an earlier press left it.
fn prime_key_window_for_background_press(
    click: &ElementClick,
    action: &str,
    front: Option<i32>,
) -> anyhow::Result<bool> {
    let pid = click.pid;
    let native = || !super::type_text::is_browser_pid(pid) && !crate::browser::is_electron(pid);
    if !press_needs_key_window(action, front, pid, native) {
        return Ok(false);
    }
    ensure_sheet_target(&click.element)?;
    Dispatch::current().check()?;
    if crate::input::skylight::is_window_still_activated(pid, click.wid) {
        return Ok(false);
    }
    let settle = std::time::Duration::from_millis(80);
    Ok(crate::input::skylight::activate_without_raise_settled(pid, click.wid, settle).is_some())
}

/// Quiet time after an `AXPress` before the driver asks a web field for focus.
/// An `AXFocused` write made while WebKit is still handling the press fails
/// or is dropped, so the first request waits this long.
const FOCUS_REQUEST_GRACE: std::time::Duration = std::time::Duration::from_millis(40);
/// Gap between focus requests when the field still does not report focus.
const FOCUS_REQUEST_RETRY: std::time::Duration = std::time::Duration::from_millis(60);
/// How many times the driver asks a web field for focus before giving up.
const FOCUS_REQUEST_ATTEMPTS: u32 = 4;
/// The least time an enabled settle wait may have left, so the focus requests
/// above still run when the window watch already used the configured cap.
const FOCUS_REQUEST_FLOOR: std::time::Duration = std::time::Duration::from_millis(250);

/// Whether the next `AXFocused` request is due. `elapsed` is the time since the
/// press, `last_attempt` the elapsed time of the previous request. Pure.
fn focus_request_due(
    elapsed: std::time::Duration,
    attempts: u32,
    last_attempt: Option<std::time::Duration>,
) -> bool {
    if attempts >= FOCUS_REQUEST_ATTEMPTS {
        return false;
    }
    match last_attempt {
        None => elapsed >= FOCUS_REQUEST_GRACE,
        Some(at) => elapsed >= at + FOCUS_REQUEST_RETRY,
    }
}

/// Wait, off the async executor, until `element` of `pid` reports `AXFocused`
/// on two reads, or the wait runs out.
///
/// WebKit does not move DOM focus for an AX press on every text input: a
/// `<textarea>` (AXTextArea) takes the press without focusing, so the text
/// typed next goes to whichever field was focused before (in Safari, often the
/// address bar). When the field does not report focus shortly after the press,
/// the driver asks for it with `AXFocused = true` and keeps waiting. A field
/// that focuses itself returns as soon as focus is stable; a page that never
/// reports focus costs no more than `cap` (at least [`FOCUS_REQUEST_FLOOR`]).
/// `cap` is the time left of `CUA_DRIVER_WEBKIT_SETTLE_MS`; the caller skips
/// the wait when that knob is `0`.
fn wait_for_web_focus(pid: i32, element: &RetainedElement, cap: std::time::Duration) {
    let cap = cap.max(FOCUS_REQUEST_FLOOR);
    let el = element.as_ptr() as AXUIElementRef;
    let start = std::time::Instant::now();
    let mut attempts = 0u32;
    let mut last_attempt = None;
    AxWait::arm(pid, &[AxSignal::FocusedElement]).until_held(
        cap,
        std::time::Duration::from_millis(8),
        || {
            if unsafe { copy_bool_attr(el, "AXFocused") } == Some(true) {
                return true;
            }
            let elapsed = start.elapsed();
            if focus_request_due(elapsed, attempts, last_attempt) {
                attempts += 1;
                last_attempt = Some(elapsed);
                let _ = crate::input::ax_actions::focus_element(el as usize);
            }
            false
        },
    );
}

/// Whether an AX press on a text input must wait for the page to move DOM
/// focus (until AX reports focus, capped at 800 ms). Only text inputs inside web content (an `AXWebArea`
/// ancestor) have a DOM focus to settle; waiting on a native field only
/// delays the result. `in_web_area` is read only for a text input pressed
/// with `AXPress`.
fn needs_web_focus_settle(ax_action: &str, role: &str, in_web_area: impl FnOnce() -> bool) -> bool {
    ax_action == "AXPress" && matches!(role, "AXTextField" | "AXTextArea") && in_web_area()
}

/// Whether `element` or an ancestor of it inside its window is a web area.
/// Bounded so a cyclic or very deep tree cannot stall the click.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef`.
unsafe fn in_web_area(element: AXUIElementRef) -> bool {
    const MAX_DEPTH: usize = 40;
    ancestry(element, MAX_DEPTH + 1)
        .map(|node| copy_string_attr(*node, "AXRole").unwrap_or_default())
        .take_while(|role| role != "AXWindow")
        .any(|role| role == "AXWebArea")
}

/// Focus a text-entry element for a click, proving it by read-back
/// ([`element_has_keyboard_focus`], the check `type_text` and `press_key` make
/// before they type). When the `AXFocused` write does not stick, a pointer
/// click at the control's centre follows and is checked the same way.
///
/// [`element_has_keyboard_focus`]: crate::input::ax_actions::element_has_keyboard_focus
fn focus_text_entry(
    click: &ElementClick,
    role: &str,
    what: &str,
    aim: impl FnOnce() -> Option<Aim>,
) -> anyhow::Result<AxClickOutcome> {
    let (pid, element_ptr) = (click.pid, click.element.as_ptr());
    let has_focus = |ptr| crate::input::ax_actions::element_has_keyboard_focus(pid, ptr);
    let focused_by_ax = crate::input::ax_actions::with_confirmed_key_focus(
        pid,
        Some(element_ptr),
        crate::input::ax_actions::focus_element,
        has_focus,
        || Ok(()),
    )
    .is_ok();
    if focused_by_ax {
        return Ok(AxClickOutcome::verified(
            format!(
                "✅ Focused {what}: a text control has no AXPress, so the \
                 click set keyboard focus, confirmed by AX read-back."
            ),
            false,
        ));
    }
    let Some(aim) = aim() else {
        anyhow::bail!(
            "{role} has no AXPress and did not take keyboard focus from an AXFocused write; \
             no pointer route to its centre was available, so nothing else was delivered. \
             Take a fresh snapshot and click it by pixel"
        );
    };
    let delivery = PidClick::routed(click.foreground);
    click_pid(pid, aim, PointerButton::Left, 1, delivery, &|| true)?;
    let focused_by_pointer = crate::input::ax_actions::with_confirmed_key_focus(
        pid,
        Some(element_ptr),
        |_| Ok(()),
        has_focus,
        || Ok(()),
    )
    .is_ok();
    let (x, y) = aim.screen;
    if focused_by_pointer {
        return Ok(AxClickOutcome::verified(
            format!(
                "✅ Focused {what} with a pointer click at its centre \
                 ({x:.0}, {y:.0}): the AXFocused write did not stick; focus confirmed by AX \
                 read-back."
            ),
            true,
        ));
    }
    Ok(AxClickOutcome {
        summary: format!(
            "📨 Clicked {what} at its centre ({x:.0}, {y:.0}), but neither \
             that click nor an AXFocused write gave it keyboard focus; the application still \
             reports another element focused."
        ),
        via_pixel: true,
        ..AxClickOutcome::default()
    })
}

/// Whether a gate already decided for `window_id` also covers a pointer event
/// there: it read the facts once, nothing changed since, and they allow it.
fn gate_covers_pointer(
    gate: &super::BackgroundGateOutcome,
    pid: i32,
    window_id: u32,
    current_epoch: u64,
) -> bool {
    use cua_driver_core::background_input::{decide_background_input, ExactWindowTarget};
    let target = ExactWindowTarget { pid, window_id };
    !gate.retried
        && gate.gate_epoch == current_epoch
        && decide_background_input(target, &gate.facts, BackgroundAction::WindowPointer)
            .is_execute()
}

/// Click an element that does not advertise AXPress by what it can take
/// instead. `None` when nothing fits: the press may still be honored.
///
/// A click on an AppKit collection item is frequently represented by a label
/// child or row that does not advertise AXPress. Prefer a bounded,
/// read-back-verified AXSelected write over dispatching a known hollow press
/// or forcing the caller onto a less stable pixel coordinate.
fn click_without_press(
    click: &ElementClick,
    role: &str,
    what: &str,
    center: Option<(f64, f64)>,
) -> anyhow::Result<Option<AxClickOutcome>> {
    use crate::input::ax_actions;
    let pid = click.pid;
    let element_ptr = click.element.as_ptr();
    let element = element_ptr as AXUIElementRef;
    let plain = click.modifiers.is_empty();
    if plain {
        if let Some(selected) = ax_actions::select_nearest_container(element_ptr) {
            return Ok(Some(AxClickOutcome::verified(
                format!("✅ Selected nearest {selected} for {what}; confirmed AXSelected=true."),
                false,
            )));
        }
    }
    let selection = ax_actions::capture_nearest_container_selection(element_ptr);
    if let Some((selection, aim)) = selection
        .as_ref()
        .and_then(|selection| Some((selection, click.pixel_target(selection.center()?)?)))
    {
        return select_by_click(click, selection, aim, what).map(Some);
    }
    if !plain {
        return Ok(None);
    }

    // Nothing selectable around this element. A text-entry role has no
    // AXPress: its click means "put the caret here", so focus it instead
    // of pressing an action it does not have. Any selectable ancestor
    // keeps the selection path, even when its pixel route was refused,
    // so clicking a Finder filename label never enters rename mode.
    let aim = || center.and_then(|point| click.pixel_target(point));
    if is_text_entry_role(role) && selection.is_none() {
        return focus_text_entry(click, role, what, aim).map(Some);
    }

    // On web content the press would be hollow: Chromium advertises and
    // performs AXPress only in screen-reader mode, which an embedder such as
    // Dia never enters, and AX returns success for a press never advertised.
    if !super::type_text::target_in_web_area(pid, Some(element_ptr), Some(click.wid)) {
        return Ok(None);
    }
    // An overlay can cover the centre without changing the element's AX
    // identity, before the click or once the cursor primer hovers it. The
    // element under the point is pinned here and must still be there right
    // before mouse-down; on a miss no button event reaches it and the AX
    // press runs instead. Checking only that it sits inside the target would
    // let a child the hover reveals, such as a card's Delete button, take a
    // click meant for the card.
    let Some(aim) = aim() else {
        return Ok(None);
    };
    let (x, y) = aim.screen;
    let under_point = || element_at_screen_position(pid, x, y);
    let Some(aimed) = under_point().filter(|hit| unsafe { is_self_or_ancestor(**hit, element) })
    else {
        return Ok(None);
    };
    let still_aimed = || under_point().as_ref() == Some(&aimed);
    let delivery = PidClick::routed(click.foreground);
    let clicked = click_pid(pid, aim, PointerButton::Left, 1, delivery, &still_aimed)?;
    Ok(clicked.then(|| AxClickOutcome {
        summary: format!(
            "✅ Posted a click at the center of {what}: this web content does not advertise \
             AXPress, so the press would be a no-op (not driver-verified). Check a fresh \
             screenshot; if the page did not react, click by pixel (x,y) off that screenshot."
        ),
        via_pixel: true,
        ..AxClickOutcome::default()
    }))
}

/// Select a container that refused an AXSelected write by clicking it, proven by
/// read-back.
fn select_by_click(
    click: &ElementClick,
    selection: &crate::input::ax_actions::SelectionReadback,
    aim: Aim,
    what: &str,
) -> anyhow::Result<AxClickOutcome> {
    let Some((before, _)) = selection.observe() else {
        anyhow::bail!("selection target stopped exposing AXSelected before delivery");
    };
    let wait = AxWait::arm(click.pid, &[AxSignal::Selection]);
    let modified = !click.modifiers.is_empty();
    let left = PointerButton::Left;
    if click.foreground && modified {
        let modifiers: Vec<&str> = click.modifiers.iter().map(String::as_str).collect();
        let unchecked = || Ok(());
        click_desktop(
            click.prompt,
            aim.screen,
            left,
            1,
            &modifiers,
            true,
            &unchecked,
        )?;
    } else {
        let delivery = PidClick::routed(click.foreground);
        click_pid(click.pid, aim, left, 1, delivery, &|| true)?;
    }
    // AppKit may publish a transient AXSelected transition while the
    // event queue is still resolving the gesture, and announces that one
    // too. A selection notice therefore only wakes the read: the state must
    // hold for the whole stability window. A modified selection additionally
    // preserves every peer that was selected before delivery.
    let mut last_observation = None;
    let stable = wait.until_unbroken(
        SELECTION_CLICK_TIMEOUT,
        SELECTION_READBACK_STABILITY,
        || {
            let (after, peers_preserved) = selection.observe()?;
            last_observation = Some((after, peers_preserved));
            selection_readback_confirms(before, after, modified, peers_preserved).then_some(after)
        },
    );
    if stable.is_some() {
        return Ok(AxClickOutcome::verified(
            format!(
                "✅ Selected nearest {} for {what}; AX selection write was unavailable, so a \
                 coordinate click was delivered and confirmed by stable AXSelected read-back.",
                selection.role()
            ),
            true,
        ));
    }
    if !modified {
        anyhow::bail!(
            "coordinate click did not produce a stable AXSelected transition; \
             last_readback={last_observation:?}; retry after a fresh snapshot"
        );
    }
    anyhow::bail!(
        "foreground modified coordinate click did not produce a stable AXSelected transition \
         while preserving the prior selection; before_selected={before}, \
         last_readback={last_observation:?}; take a fresh snapshot before retrying"
    )
}

/// What a press could change, read right before it.
struct BeforePress {
    /// Armed for value and title notices.
    wait: AxWait<'static>,
    advertised: bool,
    /// The windows on screen that the press can close.
    open_windows: Vec<u32>,
    /// The window and its title, before an AXOpen.
    opened_from: Option<(Ax, String)>,
    /// The value of a radio button or checkbox.
    toggle: Option<String>,
}

/// What shows that a press ran although the app returned AX error `err`. Reporting
/// such a press as failed invites a dangerous retry.
fn landed_despite_error(
    click: &ElementClick,
    ax_action: &str,
    role: &str,
    what: &str,
    before: BeforePress,
    err: crate::ax::bindings::AXError,
) -> Option<AxClickOutcome> {
    let element_ptr = click.element.as_ptr();
    let element = element_ptr as AXUIElementRef;
    let performed = |summary| AxClickOutcome {
        summary,
        ..AxClickOutcome::default()
    };
    if let Some((window, title)) = &before.opened_from {
        if let Some(now) = unsafe { replaced_by_open(&before.wait, element, err, window, title) } {
            return Some(performed(format!(
                "✅ Performed AXOpen on {what}; the element no longer exists and the window \
                 title is now \"{now}\" (was \"{title}\"), although the app returned AX error \
                 {err}. Take a fresh snapshot before acting again."
            )));
        }
    }
    // Checked before the row-selection fallback, which writes AXSelected
    // on an ancestor: a toggle whose press landed needs no other write.
    if let Some(was) = before
        .toggle
        .as_deref()
        .filter(|_| press_error_may_have_acted(err))
    {
        if let Some(now) = settled_value(
            &before.wait,
            |now| toggle_press_shows(role, was, now),
            || state_value(element),
            SELECTION_READBACK_TIMEOUT,
            SELECTION_READBACK_STABILITY,
        ) {
            return Some(AxClickOutcome::verified(
                format!(
                    "✅ Performed {ax_action} on {what}; AXValue is now {now} (was {was}) on \
                     two reads, although the app returned AX error {err}."
                ),
                false,
            ));
        }
    }
    // Finder rows can advertise a press that fails. Only try a selection if
    // none was tried before the press, and the failed press hasn't closed the window, opened a sheet or
    // invalidated the row.
    if ax_action == "AXPress"
        && before.advertised
        && click.modifiers.is_empty()
        && click.element.observed_identity_is_current()
        && ensure_sheet_target(&click.element).is_ok()
        && Dispatch::current().admit().is_ok()
    {
        if let Some(selected) = crate::input::ax_actions::select_nearest_container(element_ptr) {
            return Some(AxClickOutcome::verified(
                format!(
                    "✅ Selected nearest {selected} for {what} after AXPress returned {err}; \
                     confirmed AXSelected=true."
                ),
                false,
            ));
        }
    }
    // A button that closes its own window (a dialog's OK, an open panel's
    // Open) or opens an attached/nested modal sheet over it (e.g. a Save
    // button raising an "already exists — Replace?" confirmation sheet) can
    // return an AX error before the app answers. No sheet blocked the element
    // immediately before the press, so either transition within the single
    // read-back window shows the press ran.
    let sheet_opened = || {
        press_error_may_have_opened_sheet(err)
            && matches!(
                click.element.ax().and_then(sheet_target),
                Some(SheetTarget::Blocked)
            )
    };
    let shown = match press_window_outcome(
        &before.open_windows,
        |id| !window_closed(*id),
        sheet_opened,
        SELECTION_READBACK_TIMEOUT,
        SELECTION_READBACK_POLL,
    )? {
        ErroringPressWindowOutcome::Closed(closed) => format!("its window {closed} closed"),
        ErroringPressWindowOutcome::OpenedSheet => {
            format!("a modal sheet opened over window {}", click.wid)
        }
    };
    Some(performed(format!(
        "Performed {ax_action} on {what}; {shown}, although the app returned AX error {err}. \
         Read the app's windows before acting again."
    )))
}

/// The value AX reports for a control, as snapshots show it.
fn state_value(element: AXUIElementRef) -> Option<String> {
    unsafe { crate::ax::bindings::copy_stringish_attr(element, "AXValue") }
        .map(|value| value.state_value)
}

fn perform_ax_click(
    click: &ElementClick,
    target: ClickTarget<'_>,
    prior: Option<i32>,
    window_verified_open_at: Option<u64>,
) -> anyhow::Result<AxClickOutcome> {
    use crate::input::ax_actions::ensure_ax_action_enabled;
    let identity = target.identity;
    let advertised = &target.actions;
    let center = target
        .frame
        .and_then(crate::ax::bindings::finite_screen_center);
    let (pid, window_id) = (click.pid, click.wid);
    let element_ptr = click.element.as_ptr();
    let element = element_ptr as AXUIElementRef;
    let ax_action = crate::ax::actions::wire_name(advertised, &click.action)?;
    let role = &identity.role;
    let title = identity.title.as_deref().unwrap_or_default();
    let what = format!("[{}] {role} \"{title}\"", click.idx);
    let watch_page = watches_page_after_press();
    ensure_ax_action_enabled(element_ptr, ax_action)?;

    let unadvertised = !advertised.iter().any(|action| action == ax_action);
    let press = ax_action == "AXPress";
    let desktop_changed = || target.epoch != desktop().snapshot().epoch;
    if press && unadvertised {
        ensure_sheet_target(&click.element)?;
        if desktop_changed() {
            ensure_observed_identity(&click.element)?;
        }
        Dispatch::current().admit()?;
        if let Some(outcome) = click_without_press(click, role, &what, center)? {
            return Ok(outcome);
        }
    }

    // A press whose effect the control's own AXValue shows.
    let toggle = is_toggle_press(ax_action, role, advertised)
        .then(|| state_value(element))
        .flatten();
    let opened_from = (ax_action == "AXOpen" && !unadvertised)
        .then(|| unsafe { window_before_open(element) })
        .flatten();
    let primed =
        !click.foreground && prime_key_window_for_background_press(click, ax_action, prior)?;
    let host = ensure_sheet_target(&click.element)?;
    let probe = watch_page && !click.foreground && press && host.web_window.is_some();
    // The windows this press can close: the addressed one and, when that is
    // only the parent, the sheet the element is in (#10318).
    let own_sheet = host.sheet_window_id().filter(|own| *own != window_id);
    let page = host
        .web_window
        .filter(|_| probe)
        .and_then(|window| crate::ax::web_effect::PageProbe::before_press(pid, role, window));
    // A control that already shows a menu gives the wait nothing to see.
    let menu_wait = watch_page && opens_menu(ax_action, role) && {
        let deadline = std::time::Instant::now() + MENU_OPEN_TIMEOUT;
        unsafe { !menu_beside(element, deadline) }
    };
    // A page scan or menu lookup may have yielded to a newly opened sheet.
    if probe || menu_wait {
        ensure_sheet_target(&click.element)?;
    }
    let time_passed = (press && unadvertised) || primed || probe || menu_wait;
    if time_passed || role == "AXMenuButton" || desktop_changed() {
        ensure_observed_identity(&click.element)?;
        ensure_ax_action_enabled(element_ptr, ax_action)?;
    }
    // A cached owner cannot prove a window was still open at the press, and only
    // a transition turns an error into a verified close. The gate's own read
    // stands while no window changed since.
    let mut open_windows: Vec<u32> = own_sheet.into_iter().chain([window_id]).collect();
    let now = desktop().snapshot();
    if time_passed
        || own_sheet.is_some()
        || !now.connected
        || window_verified_open_at != Some(now.windows_epoch)
    {
        open_windows.retain(|id| !window_closed(*id));
    }
    Dispatch::current().admit()?;
    let wait = AxWait::arm(pid, &[AxSignal::Value, AxSignal::Title]);
    let pressed_at = std::time::Instant::now();
    let err = unsafe { perform_action(element, ax_action) };
    if err != kAXErrorSuccess {
        let before = BeforePress {
            wait,
            advertised: !unadvertised,
            open_windows,
            opened_from,
            toggle,
        };
        return landed_despite_error(click, ax_action, role, &what, before, err).ok_or_else(|| {
            anyhow::anyhow!("AXUIElementPerformAction({ax_action}) returned {err}")
        });
    }

    let mut summary = format!("✅ Performed {ax_action} on {what}.");
    // The app publishes the menu after the press returns; wait so a snapshot
    // taken right after this call finds its items.
    let menu_opened = menu_wait.then(|| {
        let deadline = std::time::Instant::now() + MENU_OPEN_TIMEOUT;
        desktop()
            .poll(deadline, SELECTION_READBACK_POLL, || {
                unsafe { menu_beside(element, deadline) }.then_some(())
            })
            .is_some()
    });
    match menu_opened {
        Some(true) => summary.push_str(" Its menu is open in the accessibility tree."),
        Some(false) => summary.push_str(&format!(
            "\n⚠️ No open menu appeared in the accessibility tree within {} ms; take a fresh \
             snapshot before choosing an item.",
            MENU_OPEN_TIMEOUT.as_millis()
        )),
        None => {}
    }
    if role == "AXPopUpButton" {
        summary.push_str(&popup_options_note(element));
    }
    if unadvertised {
        let actions = if advertised.is_empty() {
            "none".into()
        } else {
            advertised.join(", ")
        };
        summary.push_str(&format!(
            "\n⚠️ Element does not advertise {ax_action} (actions: {actions}). \
             Action may have been a no-op."
        ));
    }
    if let Some((x, y)) = center {
        CursorRegistry::emit_cursor_event(&click.cursor_key, x, y, true);
        OVERLAY.send(&click.cursor_key, OverlayCommand::ClickPulse { x, y });
    }
    Ok(AxClickOutcome {
        summary,
        needs_webkit_delay: needs_web_focus_settle(ax_action, role, || unsafe {
            in_web_area(element)
        }),
        unadvertised,
        verified: menu_opened == Some(true),
        via_pixel: false,
        page: page.map(|page| (page, pressed_at)),
    })
}

/// The options of a pressed popup button and how to choose one, or nothing when
/// it lists none.
fn popup_options_note(popup: AXUIElementRef) -> String {
    let options: Vec<String> = unsafe { copy_children(popup) }
        .iter()
        .filter_map(|option| {
            let read = |name| unsafe { copy_string_attr(**option, name) }.unwrap_or_default();
            match (read("AXTitle"), read("AXValue")) {
                (title, value) if title.is_empty() && value.is_empty() => None,
                (title, value) if value.is_empty() || value == title => {
                    Some(format!("\"{title}\""))
                }
                (title, value) => Some(format!("\"{title}\" (value: {value})")),
            }
        })
        .collect();
    if options.is_empty() {
        return String::new();
    }
    format!(
        "\n\nThis is a popup/select button; its menu is open. Choose an item by clicking its \
         AXMenuItem from a fresh get_window_state, or select in one call with:\n  \
         set_value(pid, element_token, value)\nAvailable options: [{}]",
        options.join(", ")
    )
}

/// Whether this call waits to see the page react to a background web press.
/// `post_action_wait:"none"` asks the action to return without waiting, so the
/// press is reported `unverifiable` instead.
fn watches_page_after_press() -> bool {
    cua_driver_core::post_action_wait::current()
        != cua_driver_core::post_action_wait::PostActionWait::None
}

/// Text added to a background web press whose page did not change.
const BACKGROUND_WEB_NOOP_NOTE: &str = "\n⚠️ The page did not change after this background press. \
     Some web controls act only for a focused page. Check the window before retrying; if it \
     did not react, retry with delivery_mode:\"foreground\".";

/// Structured result of a dispatched AX click. AXPerformAction returning
/// success does not confirm the on-screen effect, so `verified` stays false
/// without a read-back and the tri-state `effect` is the signal:
///   * suspected_noop: the driver has evidence the press did nothing (see
///     [`NoopSuspicion`]) and it opened no window. The escalation names the
///     rung that reaches the control: a pixel click for an unadvertised
///     action, foreground delivery for an unchanged background web page.
///   * unverifiable: dispatched fine, the caller verifies via screenshot.
///
/// A window the previous action's detached tail saw says nothing about this
/// press, so only `changes.new_windows` lifts a suspected no-op.
fn ax_click_structured(
    path: &str,
    verified: bool,
    suspicion: Option<NoopSuspicion>,
    changes: &crate::window_change_detector::Changes,
) -> Value {
    let suspicion = suspicion.filter(|_| !verified && changes.new_windows.is_empty());
    let mut structured = serde_json::json!({
        "path": path,
        "verified": verified,
        "effect": if verified {
            "confirmed"
        } else if suspicion.is_some() {
            "suspected_noop"
        } else {
            "unverifiable"
        },
    });
    changes.add_window_identity(&mut structured);
    if verified {
        structured["evidence"] = serde_json::json!([{ "kind": "accessibility_readback" }]);
    }
    match suspicion {
        Some(NoopSuspicion::UnadvertisedAction) => {
            structured["escalation"] = serde_json::json!({
                "recommended": "px",
                "reason": "element does not advertise this action — the \
                           AX press likely no-op'd. Do an element px \
                           action: click by pixel (x,y) off the \
                           screenshot from get_window_state."
            });
        }
        Some(NoopSuspicion::BackgroundWebUnchanged) => {
            structured["escalation"] = serde_json::json!({
                "recommended": "foreground",
                "reason": "the page did not change within the settle window after \
                           the background press; controls that act only for a focused \
                           page ignore it. Check the window first: a press with no \
                           visible effect (a copy, a slow request) can still have \
                           acted. If it did not, retry with delivery_mode:\"foreground\" \
                           if the user allows the window to come forward."
            });
        }
        None => {}
    }
    structured
}

/// Check `click`'s `action` before any dispatch. Element clicks take the
/// AX action names `map_action` knows, or a custom action the element
/// advertises, by its `custom_actions` name or raw envelope. A pixel click
/// also takes `focus`: the background focus rung that pixel `type_text`,
/// `press_key` and `scroll` use to put the keyboard focus on a point
/// (`focus_by_pixel`). It sets AXFocused on the element under the point
/// instead of pressing it.
fn validate_click_action(action: &str, element_actions: Option<&[String]>) -> anyhow::Result<()> {
    let known = crate::input::ax_actions::map_action(action).map(|_| ());
    match element_actions {
        None if action == "focus" => Ok(()),
        Some(advertised) if known.is_err() => {
            crate::ax::actions::wire_name(advertised, action).map(|_| ())
        }
        _ => known,
    }
}

#[cfg(test)]
mod web_focus_settle_tests {
    use super::{focus_request_due, needs_web_focus_settle};
    use std::time::Duration;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// A press on a web textarea leaves focus where it was; the driver has to
    /// ask for it, but not while WebKit is still handling the press.
    #[test]
    fn the_first_focus_request_waits_out_the_press() {
        assert!(!focus_request_due(ms(0), 0, None));
        assert!(!focus_request_due(ms(39), 0, None));
        assert!(focus_request_due(ms(40), 0, None));
    }

    #[test]
    fn a_missed_focus_request_is_retried_a_few_times_then_dropped() {
        assert!(!focus_request_due(ms(80), 1, Some(ms(40))));
        assert!(focus_request_due(ms(100), 1, Some(ms(40))));
        assert!(focus_request_due(ms(300), 3, Some(ms(240))));
        assert!(!focus_request_due(ms(900), 4, Some(ms(240))));
    }

    #[test]
    fn a_text_input_in_web_content_waits_for_dom_focus() {
        assert!(needs_web_focus_settle("AXPress", "AXTextField", || true));
        assert!(needs_web_focus_settle("AXPress", "AXTextArea", || true));
    }

    #[test]
    fn a_native_text_input_does_not_wait() {
        assert!(!needs_web_focus_settle("AXPress", "AXTextField", || false));
    }

    #[test]
    fn only_a_press_on_a_text_input_is_considered() {
        for (action, role) in [
            ("AXShowMenu", "AXTextField"),
            ("AXPress", "AXButton"),
            ("AXPress", "AXCheckBox"),
        ] {
            assert!(!needs_web_focus_settle(action, role, || {
                panic!("ancestors are not read for {action} on {role}")
            }));
        }
    }
}

#[cfg(test)]
mod text_entry_click_tests {
    use super::is_text_entry_role;

    #[test]
    fn a_click_on_a_text_entry_role_means_focus() {
        for role in [
            "AXTextField",
            "AXTextArea",
            "AXSecureTextField",
            "AXSearchField",
            "AXComboBox",
            "AXDateField",
            "AXTimeField",
        ] {
            assert!(is_text_entry_role(role), "{role}");
        }
    }

    #[test]
    fn a_click_on_any_other_role_keeps_its_press() {
        for role in [
            "AXButton",
            "AXStaticText",
            "AXCheckBox",
            "AXRow",
            "AXCell",
            "",
        ] {
            assert!(!is_text_entry_role(role), "{role}");
        }
    }
}

#[cfg(test)]
mod selection_fallback_tests {
    use super::{selection_readback_confirms, Aim};

    #[test]
    fn selection_pixel_uses_container_center_in_both_coordinate_spaces() {
        let bounds = crate::windows::WindowBounds {
            x: 100.0,
            y: 80.0,
            width: 640.0,
            height: 480.0,
        };
        assert_eq!(
            Aim::over(7, (360.0, 240.0), &bounds),
            Aim::in_window(7, (360.0, 240.0), (260.0, 160.0))
        );
    }

    #[test]
    fn plain_click_requires_selected_readback() {
        assert!(selection_readback_confirms(false, true, false, true));
        assert!(selection_readback_confirms(true, true, false, true));
        assert!(!selection_readback_confirms(false, false, false, true));
    }

    #[test]
    fn modified_click_requires_a_transition_and_preserves_prior_selection() {
        assert!(selection_readback_confirms(false, true, true, true));
        assert!(selection_readback_confirms(true, false, true, true));
        assert!(!selection_readback_confirms(true, true, true, true));
        assert!(!selection_readback_confirms(false, true, true, false));
    }
}

struct PendingAxGather<T> {
    handle: Option<tokio::task::JoinHandle<T>>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl<T> PendingAxGather<T> {
    fn spawn(
        enabled: bool,
        spawn_ax: impl FnOnce(
            std::sync::Arc<std::sync::atomic::AtomicBool>,
        ) -> tokio::task::JoinHandle<T>,
    ) -> Self {
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let handle = enabled.then(|| spawn_ax(std::sync::Arc::clone(&cancel)));
        Self { handle, cancel }
    }

    async fn take_result(&mut self) -> Option<T> {
        let result = self.handle.as_mut()?.await.ok();
        self.handle = None;
        result
    }
}

impl<T> Drop for PendingAxGather<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            // Flip the worker's cancel flag synchronously before aborting the
            // Tokio task so a blocking worker starts draining immediately.
            self.cancel
                .store(true, std::sync::atomic::Ordering::Release);
            handle.abort();
        }
    }
}

fn should_prespawn_ax_gather(pid: i32, cached_owner_pid: Option<i32>) -> bool {
    pid > 0 && cached_owner_pid == Some(pid)
}

fn usable_pregathered_ax(
    source: super::px_frame::PxFrameSource,
    pre: super::PreGatheredAx,
    snap_connected: bool,
    snap_epoch: u64,
    snap_windows_epoch: u64,
) -> Option<super::PreGatheredAx> {
    (source != super::px_frame::PxFrameSource::Captured
        && snap_connected == pre.connected
        && snap_epoch == pre.epoch
        && snap_windows_epoch == pre.windows_epoch)
        .then_some(pre)
}

fn speculative_coop_deadline(spec_started: std::time::Instant) -> std::time::Instant {
    spec_started + super::GATE_COOPERATIVE_BUDGET
}

struct SpeculativeWorkerOutput {
    frame: super::px_frame::WindowPxFrame,
    source: super::px_frame::PxFrameSource,
    started: std::time::Instant,
    outcome: crate::ax::exact_target::AxGatherOutcome,
    after_connected: bool,
    after_epoch: u64,
    after_windows_epoch: u64,
    after_obs_gen: Option<u64>,
    after_token: (u64, u64),
}

enum SpeculativeRun {
    Cancelled,
    FrameNeedsFallback {
        frame_ms: u64,
    },
    Evaluated {
        frame_ms: u64,
        output: Box<SpeculativeWorkerOutput>,
    },
}

enum SpeculativeDecision {
    Accepted {
        frame: super::px_frame::WindowPxFrame,
        source: super::px_frame::PxFrameSource,
        pre: Box<super::PreGatheredAx>,
        px_ms: u64,
        gate_ms: u64,
    },
    Fallback {
        px_ms: u64,
        gate_ms: u64,
        pre: Option<Box<super::PreGatheredAx>>,
        gate_err: Option<super::GateRunError>,
    },
}

fn evaluate_speculative_run(
    run: Result<SpeculativeRun, super::GateRunError>,
    cached_bounds: &crate::windows::WindowBounds,
    before_epoch: u64,
    before_windows_epoch: u64,
    expected_obs_gen: u64,
    expected_token: (u64, u64),
    wall_ms: u64,
) -> SpeculativeDecision {
    match run {
        Ok(SpeculativeRun::Evaluated { frame_ms, output }) => {
            let px_ms = frame_ms.min(wall_ms);
            let gate_ms = wall_ms.saturating_sub(px_ms);
            let out = *output;
            let still_valid = out.outcome.ax.ax_window_present
                && out.outcome.ax_target_exact
                && out.outcome.ax.target_minimized == Some(false)
                && out.outcome.ax.app_hidden == Some(false)
                && !out.outcome.ax.app_unresponsive
                && !out.outcome.ax.screen_locked
                && !out.outcome.lock_probe_timed_out
                && out.outcome.ipc_stop.is_none()
                && out.outcome.target_frame.is_some_and(|frame| {
                    crate::ax::exact_target::ax_frame_matches_bounds(frame, cached_bounds)
                })
                && out.after_connected
                && out.after_epoch == before_epoch
                && out.after_windows_epoch == before_windows_epoch
                && out.after_obs_gen == Some(expected_obs_gen)
                && out.after_token == expected_token;
            let pre = Box::new(super::PreGatheredAx {
                ax: out.outcome.ax,
                focused_window: out.outcome.focused_window,
                count_competing_keyboard: false,
                connected: true,
                epoch: before_epoch,
                windows_epoch: before_windows_epoch,
                started: out.started,
                ipc_stop: out.outcome.ipc_stop,
                lock_probe_timed_out: out.outcome.lock_probe_timed_out,
                ax_ms: out.outcome.ax_ms,
                lock_ms: out.outcome.lock_ms,
            });
            if still_valid {
                SpeculativeDecision::Accepted {
                    frame: out.frame,
                    source: out.source,
                    pre,
                    px_ms,
                    gate_ms,
                }
            } else {
                SpeculativeDecision::Fallback {
                    px_ms,
                    gate_ms,
                    pre: Some(pre),
                    gate_err: None,
                }
            }
        }
        Ok(SpeculativeRun::FrameNeedsFallback { frame_ms }) => SpeculativeDecision::Fallback {
            px_ms: wall_ms.max(frame_ms),
            gate_ms: 0,
            pre: None,
            gate_err: None,
        },
        Ok(SpeculativeRun::Cancelled) => SpeculativeDecision::Fallback {
            px_ms: 0,
            gate_ms: wall_ms,
            pre: None,
            gate_err: None,
        },
        Err(err) => SpeculativeDecision::Fallback {
            px_ms: 0,
            gate_ms: wall_ms,
            pre: None,
            gate_err: Some(err),
        },
    }
}

fn apply_gate_telemetry(timings: &mut ClickTimings, telemetry: super::GateTelemetry) {
    timings.aim_gate_gathers = telemetry.gathers;
    timings.aim_gate_ax_ms = telemetry.ax_ms;
    timings.aim_gate_lock_ms = telemetry.lock_ms;
    timings.aim_gate_stop = telemetry.stop;
}

#[allow(clippy::type_complexity)]
async fn run_with_optional_pregather<Ax, Px, Out, E>(
    pid: i32,
    cached_owner_pid: Option<i32>,
    spawn_ax: impl FnOnce(std::sync::Arc<std::sync::atomic::AtomicBool>) -> tokio::task::JoinHandle<Ax>,
    px_fut: impl std::future::Future<Output = Result<Px, E>>,
    admit: impl FnOnce(Px) -> Result<(Out, super::px_frame::PxFrameSource), E>,
) -> (
    Result<(Out, super::px_frame::PxFrameSource, Option<Ax>), E>,
    u64,
    u64,
)
where
    Ax: Send + 'static,
{
    let mut pending_ax =
        PendingAxGather::spawn(should_prespawn_ax_gather(pid, cached_owner_pid), spawn_ax);
    let px_started = std::time::Instant::now();
    let px_res = px_fut.await;
    let px_ms = elapsed_ms(px_started);
    let px = match px_res {
        Ok(px) => px,
        Err(err) => return (Err(err), px_ms, 0),
    };
    let (out, source) = match admit(px) {
        Ok(admitted) => admitted,
        Err(err) => return (Err(err), px_ms, 0),
    };
    let ax_wait_started = std::time::Instant::now();
    let ax = if source != super::px_frame::PxFrameSource::Captured {
        pending_ax.take_result().await
    } else {
        None
    };
    let ax_wait_ms = elapsed_ms(ax_wait_started);
    (Ok((out, source, ax)), px_ms, ax_wait_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn element_multi_clicks_preserve_the_gesture_unless_ax_open_is_advertised() {
        let open = ["AXOpen".to_owned()];
        assert_eq!(element_pointer_gesture("left", 2, &open), None);
        assert_eq!(
            element_pointer_gesture("left", 2, &[]),
            Some("double-click")
        );
        assert_eq!(
            element_pointer_gesture("left", 3, &open),
            Some("triple-click")
        );
        assert_eq!(
            element_pointer_gesture("middle", 1, &open),
            Some("middle-click")
        );
        assert_eq!(element_pointer_gesture("right", 1, &open), None);
    }

    #[test]
    fn element_pointer_result_reports_dispatch_without_verifying_focus_or_effect() {
        for (delivery, path, label) in [
            (
                ElementPointerDelivery::BackgroundCgEvent,
                "cgevent",
                "background CGEvent",
            ),
            (
                ElementPointerDelivery::ForegroundAssistedCgEvent,
                "cgevent_fg",
                "CGEvent with foreground assist; activation not verified",
            ),
            (
                ElementPointerDelivery::ForegroundHid,
                "cgevent_fg",
                "foreground HID",
            ),
        ] {
            let result = element_pointer_result(42, 7, "middle-click", delivery);
            let structured = result.structured_content.as_ref().expect("delivery facts");
            assert_eq!(structured["path"], path);
            assert_eq!(structured["verified"], false);
            assert_eq!(structured["effect"], "unverifiable");
            let serialized = serde_json::to_value(&result).expect("serializable tool result");
            let text = serialized["content"][0]["text"]
                .as_str()
                .expect("text result");
            assert!(text.contains("pid 42 at element [7]"));
            assert!(text.contains(label));
            assert!(text.contains("not driver-verified"));
            assert_eq!(result.is_error, None);
        }
    }

    /// The pixel focus rung keeps working after unknown AX action names
    /// started refusing: background pixel typing into Electron depended on it.
    #[test]
    fn pixel_click_accepts_the_internal_focus_action() {
        let pixel = None;
        let element = Some(&[][..]);
        assert!(validate_click_action("focus", pixel).is_ok());
        assert!(validate_click_action("press", pixel).is_ok());
        assert!(validate_click_action("show_alternate_ui", element).is_ok());
        assert!(validate_click_action("focus", element).is_err());
        assert!(validate_click_action("hover", element).is_err());
        assert!(validate_click_action("hover", pixel).is_err());
        let paste = ["Name:Paste\nTarget:0x0\nSelector:(null)".to_owned()];
        assert!(validate_click_action("Paste", Some(&paste[..])).is_ok());
    }

    fn window(window_id: u32) -> crate::window_change_detector::WindowEvent {
        crate::window_change_detector::WindowEvent {
            window_id,
            pid: 1,
            app_name: "App".into(),
            title: String::new(),
        }
    }

    const UNADVERTISED: Option<NoopSuspicion> = Some(NoopSuspicion::UnadvertisedAction);

    /// A late window from the previous action must not turn this press's
    /// suspected no-op into `unverifiable` and drop the pixel escalation.
    #[test]
    fn ax_click_result_ignores_the_previous_actions_late_window() {
        use crate::window_change_detector::Changes;
        let earlier_only = Changes {
            earlier_new_windows: vec![window(7)],
            ..Changes::no_change()
        };
        let r = ax_click_structured("ax", false, UNADVERTISED, &earlier_only);
        assert_eq!(r["effect"], "suspected_noop");
        assert_eq!(r["escalation"]["recommended"], "px");
        assert!(r.get("new_windows").is_none());
        assert_eq!(r["earlier_new_windows"][0]["window_id"], 7);

        let opened_now = Changes {
            new_windows: vec![window(8)],
            ..Changes::no_change()
        };
        let r = ax_click_structured("ax", false, UNADVERTISED, &opened_now);
        assert_eq!(r["effect"], "unverifiable");
        assert!(r.get("escalation").is_none());
        assert_eq!(r["new_windows"][0]["window_id"], 8);
        assert!(r.get("earlier_new_windows").is_none());

        let r = ax_click_structured("ax", false, UNADVERTISED, &Changes::no_change());
        assert_eq!(r["effect"], "suspected_noop");
        assert!(r.get("new_windows").is_none());
        let r = ax_click_structured("ax", false, None, &Changes::no_change());
        assert_eq!(r["effect"], "unverifiable");
        assert!(r.get("escalation").is_none());
        let r = ax_click_structured("cgevent", true, UNADVERTISED, &opened_now);
        assert_eq!(r["effect"], "confirmed");
        assert_eq!(r["evidence"][0]["kind"], "accessibility_readback");
        assert!(r.get("escalation").is_none());
    }

    /// #4243: a background press on web content that left the page unchanged
    /// is a suspected no-op that points at foreground delivery, the rung that
    /// reaches focus-gated controls. A window it opened lifts the suspicion.
    #[test]
    fn unchanged_background_web_press_escalates_to_foreground() {
        use crate::window_change_detector::Changes;
        let web = Some(NoopSuspicion::BackgroundWebUnchanged);
        let r = ax_click_structured("ax", false, web, &Changes::no_change());
        assert_eq!(r["effect"], "suspected_noop");
        assert_eq!(r["escalation"]["recommended"], "foreground");
        assert!(r["escalation"]["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("delivery_mode:\"foreground\"")));

        let opened_now = Changes {
            new_windows: vec![window(9)],
            ..Changes::no_change()
        };
        let r = ax_click_structured("ax", false, web, &opened_now);
        assert_eq!(r["effect"], "unverifiable");
        assert!(r.get("escalation").is_none());
    }

    /// #6082: only a press or show-menu on a control that owns its menu waits.
    #[test]
    fn only_menu_owning_controls_wait_for_their_menu() {
        for role in ["AXMenuButton", "AXPopUpButton"] {
            assert!(opens_menu("AXPress", role), "{role}");
            assert!(opens_menu("AXShowMenu", role), "{role}");
            assert!(!opens_menu("AXConfirm", role), "{role}");
        }
        assert!(!opens_menu("AXPress", "AXMenuBarItem"));
        assert!(!opens_menu("AXPress", "AXButton"));
        assert!(!opens_menu("AXShowMenu", "AXButton"));
    }

    /// A press the driver confirmed, or one it has no evidence against, never
    /// reads as a no-op.
    #[test]
    fn noop_suspicion_needs_evidence() {
        let outcome = |unadvertised, verified| AxClickOutcome {
            unadvertised,
            verified,
            ..AxClickOutcome::default()
        };
        assert_eq!(outcome(false, false).noop_suspicion(), None);
        assert_eq!(
            outcome(true, false).noop_suspicion(),
            Some(NoopSuspicion::UnadvertisedAction)
        );
        assert_eq!(outcome(true, true).noop_suspicion(), None);
    }

    /// #3835: Finder's toolbar view switcher applies an AXPress and returns
    /// -25205. Only a radio button or checkbox qualifies for the read-back.
    #[test]
    fn toggle_press_is_an_advertised_press_on_a_radio_or_checkbox() {
        let press = vec!["AXPress".to_owned()];
        assert!(is_toggle_press("AXPress", "AXRadioButton", &press));
        assert!(is_toggle_press("AXPress", "AXCheckBox", &press));
        assert!(
            !is_toggle_press("AXPress", "AXButton", &press),
            "a button has no value that shows the press"
        );
        assert!(!is_toggle_press("AXPick", "AXRadioButton", &press));
        assert!(
            !is_toggle_press("AXPress", "AXRadioButton", &[]),
            "AXPress not advertised"
        );
    }

    /// #7086: a background pixel click on an element that does not advertise
    /// AXPress (an Excel toolbar group, a Finder list cell) reported "pressed
    /// the background element via AX" while nothing changed. Whatever the
    /// toolkit, only an advertised press or a focus is taken by the hit-test.
    #[test]
    fn hit_test_acts_only_on_an_advertised_press_or_a_focus() {
        let press = || vec!["AXPress".to_owned()];
        let no_press = || vec!["AXShowMenu".to_owned()];
        let native = || false;
        assert!(hit_test_acts_on(false, native, press));
        assert!(hit_test_acts_on(true, native, no_press));
        assert!(
            !hit_test_acts_on(false, native, no_press),
            "a press the element does not advertise"
        );
        assert!(!hit_test_acts_on(false, native, Vec::new));
    }

    /// #5484: an AXPress on web content drops the click's coordinates, so a
    /// canvas or a caret placement never sees it. The hit-test leaves web
    /// content to the routed pixel click without reading its actions; a
    /// focus is still taken.
    #[test]
    fn hit_test_leaves_web_content_to_the_pixel_click() {
        assert!(!hit_test_acts_on(
            false,
            || true,
            || panic!("a web element's actions are not read")
        ));
        assert!(hit_test_acts_on(
            true,
            || panic!("a focus reads nothing"),
            Vec::new
        ));
    }

    /// Only errors an app returns after acting qualify; errors that mean the
    /// request never reached the app keep failing (#3835).
    #[test]
    fn only_errors_an_app_returns_after_acting_qualify() {
        assert!(press_error_may_have_acted(-25200));
        assert!(press_error_may_have_acted(-25205));
        assert!(press_error_may_have_acted(-25206));
        for refused in [-25201, -25202, -25204, -25211] {
            assert!(!press_error_may_have_acted(refused), "{refused}");
        }
    }

    #[test]
    fn only_dispatched_errors_qualify_for_opened_sheet_recovery() {
        for may_have_opened in [-25200, -25204, -25205, -25206] {
            assert!(
                press_error_may_have_opened_sheet(may_have_opened),
                "{may_have_opened}"
            );
        }
        for never_dispatched in [-25201, -25202, -25211] {
            assert!(
                !press_error_may_have_opened_sheet(never_dispatched),
                "{never_dispatched}"
            );
        }
    }

    #[test]
    fn only_a_window_open_before_the_press_counts_as_closed_or_sheet_blocked_by_it() {
        let tick = std::time::Duration::from_millis(1);
        assert_eq!(
            press_window_outcome(&[7], |_| false, || false, tick, tick),
            Some(ErroringPressWindowOutcome::Closed(7))
        );
        assert_eq!(
            press_window_outcome(&[7], |_| true, || true, tick, tick),
            Some(ErroringPressWindowOutcome::OpenedSheet)
        );
        // Already gone before the press: not its doing, and not even polled.
        let polled = || panic!("a window missing before the press must not be polled");
        assert_eq!(
            press_window_outcome(&[], |_| polled(), polled, tick, tick),
            None
        );
    }

    /// #10318: pressing an alert button through a snapshot of the window the
    /// alert is attached to closes the alert, not that window.
    #[test]
    fn a_sheet_button_addressed_through_the_parent_window_closes_its_own_sheet() {
        let tick = std::time::Duration::from_millis(1);
        let (parent, alert) = (596, 597);
        assert_eq!(
            press_window_outcome(&[alert, parent], |id| *id == parent, || false, tick, tick),
            Some(ErroringPressWindowOutcome::Closed(alert))
        );
        assert_eq!(
            press_window_outcome(&[alert, parent], |_| true, || false, tick, tick),
            None,
            "the alert is still open"
        );
    }

    #[test]
    fn a_window_that_closes_or_opens_a_sheet_late_counts_and_an_unchanged_one_does_not() {
        let tick = std::time::Duration::from_millis(1);
        let mut close_reads = 0;
        assert_eq!(
            press_window_outcome(
                &[7],
                |_| {
                    close_reads += 1;
                    close_reads < 3
                },
                || false,
                std::time::Duration::from_millis(200),
                tick,
            ),
            Some(ErroringPressWindowOutcome::Closed(7))
        );
        let mut sheet_reads = 0;
        assert_eq!(
            press_window_outcome(
                &[7],
                |_| true,
                || {
                    sheet_reads += 1;
                    sheet_reads >= 3
                },
                std::time::Duration::from_millis(200),
                tick,
            ),
            Some(ErroringPressWindowOutcome::OpenedSheet)
        );
        // Closing takes precedence over sheet detection on the same tick.
        assert_eq!(
            press_window_outcome(
                &[7],
                |_| false,
                || panic!("a closed window must return Closed before checking sheet state"),
                std::time::Duration::from_millis(200),
                tick,
            ),
            Some(ErroringPressWindowOutcome::Closed(7))
        );
        assert_eq!(
            press_window_outcome(
                &[7],
                |_| true,
                || false,
                std::time::Duration::from_millis(5),
                tick,
            ),
            None
        );
    }

    /// A checkbox press shows as any state change; a radio press only as the
    /// radio becoming selected.
    #[test]
    fn toggle_press_shows_as_the_value_the_press_produces() {
        assert!(toggle_press_shows("AXCheckBox", "0", "1"));
        assert!(toggle_press_shows("AXCheckBox", "1", "0"));
        assert!(toggle_press_shows("AXCheckBox", "2", "1"), "mixed state");
        assert!(!toggle_press_shows("AXCheckBox", "1", "1"));
        assert!(toggle_press_shows("AXRadioButton", "0", "1"));
        assert!(
            !toggle_press_shows("AXRadioButton", "1", "0"),
            "a radio turning off was another radio's press"
        );
        assert!(!toggle_press_shows("AXRadioButton", "1", "1"));
    }

    /// A wait for an app that never sends a notice.
    fn silent() -> AxWait<'static> {
        AxWait::arm(0, &[])
    }

    /// Finder's AXOpen on a folder: -25205, the icon is destroyed and the
    /// window title moves to the folder. Anything less keeps the error.
    #[test]
    fn an_erroring_open_counts_only_when_its_element_is_gone_and_the_window_changed() {
        use crate::ax::bindings::{
            kAXErrorAttributeUnsupported, kAXErrorFailure, kAXErrorInvalidUIElement,
            kAXErrorSuccess,
        };
        let ms = std::time::Duration::from_millis;
        let run = |err, gone_after: usize, after: &str, timeout| {
            let mut reads = 0;
            replaced_element_title(
                &silent(),
                err,
                "findme",
                || {
                    reads += 1;
                    reads > gone_after
                },
                || Some(after.to_string()),
                timeout,
            )
        };
        assert_eq!(
            run(kAXErrorAttributeUnsupported, 3, "old", ms(5_000)),
            Some("old".to_string())
        );
        // The element is still there: a real failure.
        assert_eq!(
            run(kAXErrorAttributeUnsupported, usize::MAX, "old", ms(30)),
            None
        );
        // Gone, but the window did not change.
        assert_eq!(run(kAXErrorAttributeUnsupported, 0, "findme", ms(30)), None);
        // Other errors, including a stale handle's, are never reinterpreted.
        for err in [kAXErrorInvalidUIElement, kAXErrorFailure, kAXErrorSuccess] {
            assert_eq!(
                replaced_element_title(
                    &silent(),
                    err,
                    "findme",
                    || panic!("probed after {err}"),
                    || panic!("probed after {err}"),
                    ms(30),
                ),
                None
            );
        }
    }

    /// An erroring toggle press counts only when the value shows the press
    /// and a second read agrees on it.
    #[test]
    fn erroring_toggle_press_counts_only_when_its_value_settles() {
        let zero = std::time::Duration::ZERO;
        let settled = |reads: Vec<Option<&str>>| {
            let mut reads = reads.into_iter().map(|read| read.map(str::to_owned));
            let shows = |now: &str| toggle_press_shows("AXRadioButton", "0", now);
            settled_value(&silent(), shows, || reads.next().flatten(), zero, zero)
        };
        assert_eq!(settled(vec![Some("1"), Some("1")]), Some("1".to_owned()));
        assert_eq!(settled(vec![Some("1"), Some("0")]), None, "flickered back");
        assert_eq!(settled(vec![Some("1"), None]), None, "second read failed");
        assert_eq!(settled(vec![Some("0")]), None, "never moved");
        assert_eq!(settled(vec![None]), None, "unreadable");
    }

    /// Surface 5: schema must advertise the new `button` field with the three
    /// canonical values and default to "left". Hermes / Codex / Claude Code
    /// consumers branch on this enum being present.
    #[test]
    fn background_press_needs_the_key_window_only_in_a_native_background_app() {
        assert!(press_needs_key_window("AXPress", Some(1), 2, || true));
        assert!(
            !press_needs_key_window("AXPress", Some(2), 2, || true),
            "frontmost"
        );
        assert!(
            !press_needs_key_window("AXPress", Some(1), 2, || false),
            "browser or Electron"
        );
        assert!(!press_needs_key_window("AXShowMenu", Some(1), 2, || true));
    }

    #[test]
    fn schema_advertises_button_enum() {
        let d = cua_driver_core::os_backend::Operation::Click
            .definition(cua_driver_contract::Platform::Macos);
        let props = d.input_schema.get("properties").expect("properties");
        let button = props.get("button").expect("button field present");
        let kind = button.get("type").and_then(|v| v.as_str());
        assert_eq!(kind, Some("string"));
        let enum_vals: Vec<&str> = button
            .get("enum")
            .and_then(|v| v.as_array())
            .expect("button.enum present")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(enum_vals.contains(&"left"));
        assert!(enum_vals.contains(&"right"));
        assert!(enum_vals.contains(&"middle"));
        assert_eq!(props["capture_id"]["type"], "string");
    }

    /// Regression for the Swift→Rust port gap: only a raw background left
    /// click with an exact window may intentionally activate the target
    /// without raising it. Other background buttons retain strict suppression,
    /// and the explicit foreground rung owns its separate activation.
    #[test]
    fn raw_background_left_click_restores_focus_without_raise_policy() {
        assert_eq!(
            pixel_activation_policy("left", false, true, PixelClickRoute::BackgroundPid),
            PixelActivationPolicy::AllowTargetWithoutRaise
        );
        assert_eq!(
            pixel_activation_policy("left", false, false, PixelClickRoute::BackgroundPid),
            PixelActivationPolicy::SuppressTarget
        );
        assert_eq!(
            pixel_activation_policy("right", false, true, PixelClickRoute::BackgroundPid),
            PixelActivationPolicy::SuppressTarget
        );
        assert_eq!(
            pixel_activation_policy("middle", false, true, PixelClickRoute::BackgroundPid),
            PixelActivationPolicy::SuppressTarget
        );
        assert_eq!(
            pixel_activation_policy("left", true, true, PixelClickRoute::ForegroundHid),
            PixelActivationPolicy::ForegroundAssist
        );
        assert_eq!(
            pixel_activation_policy("left", false, true, PixelClickRoute::BackgroundJavaAwt),
            PixelActivationPolicy::SuppressTarget,
            "Java AWT receives background clicks without activate-without-raise"
        );
    }

    #[test]
    fn a_gate_covers_the_pointer_only_when_read_at_once_unchanged_and_visible() {
        use cua_driver_core::background_input::{
            BackgroundTargetFacts, ElementAncestry, WindowServerOwnership,
        };
        let gate = |retried, app_hidden| super::super::BackgroundGateOutcome {
            under_lock: false,
            retried,
            gathers: if retried { 2 } else { 1 },
            window: None,
            focused_window: None,
            gate_epoch: 12,
            gate_windows_epoch: 4,
            facts: BackgroundTargetFacts {
                window_server: WindowServerOwnership::SamePid,
                ax_window_present: true,
                target_minimized: Some(false),
                app_hidden: Some(app_hidden),
                competing_keyboard_destinations: 0,
                element: ElementAncestry::ProvenDescendant,
                screen_locked: false,
                locked_on_screen_siblings: None,
                app_unresponsive: false,
            },
            ax_ms: 0,
            lock_ms: 0,
            stop: None,
        };
        assert!(gate_covers_pointer(&gate(false, false), 42, 10, 12));
        assert!(!gate_covers_pointer(&gate(false, false), 42, 10, 13));
        assert!(!gate_covers_pointer(&gate(true, false), 42, 10, 12));
        assert!(!gate_covers_pointer(&gate(false, true), 42, 10, 12));
    }

    #[test]
    fn foreground_hid_click_maps_dead_and_mismatched_windows_to_structured_refusals() {
        let pid = std::process::id() as libc::pid_t;
        let start = std::time::Instant::now();
        let missing = crate::input::skylight::with_foreground_hid_activation_prepared(
            pid,
            0,
            || panic!("must not prepare a click on a closed window"),
            || panic!("must not dispatch a click to a closed window"),
        )
        .unwrap_err();
        assert!(
            start.elapsed() < std::time::Duration::from_millis(200),
            "dead window must fail fast without waiting for focus settle"
        );

        let mismatch: anyhow::Error = crate::input::skylight::check_window_owner_from(
            42,
            122,
            crate::windows::WindowOwner::ForeignPid {
                owner_pid: 99,
                owner_app_name: "Browser".into(),
            },
        )
        .unwrap_err()
        .into();

        let px_missing =
            pixel_click_error(pid, 0, PixelClickRoute::ForegroundHid, "click", &missing);
        assert_eq!(px_missing.is_error, Some(true));
        let px_missing_body = px_missing.structured_content.expect("structured refusal");
        assert_eq!(px_missing_body["code"], "window_not_found");
        assert_eq!(px_missing_body["effect"], "refused");
        assert_eq!(px_missing_body["dispatched"], false);
        assert_eq!(px_missing_body["pid"], pid);
        assert_eq!(px_missing_body["window_id"], 0);
        assert_eq!(
            px_missing_body["message"],
            "window_id 0 is closed, stale, or unknown"
        );

        let px_mismatch =
            pixel_click_error(42, 122, PixelClickRoute::ForegroundHid, "click", &mismatch);
        assert_eq!(px_mismatch.is_error, Some(true));
        let px_mismatch_body = px_mismatch.structured_content.expect("structured refusal");
        assert_eq!(px_mismatch_body["code"], "window_pid_mismatch");
        assert_eq!(px_mismatch_body["effect"], "refused");
        assert_eq!(px_mismatch_body["dispatched"], false);
        assert_eq!(px_mismatch_body["pid"], 42);
        assert_eq!(px_mismatch_body["window_id"], 122);
        assert_eq!(px_mismatch_body["owner_pid"], 99);
        assert_eq!(px_mismatch_body["owner_app_name"], "Browser");

        let px_other = pixel_click_error(
            42,
            7,
            PixelClickRoute::ForegroundHid,
            "click",
            &anyhow::anyhow!("window never focused"),
        );
        assert_eq!(
            px_other.structured_content.unwrap()["code"],
            "foreground_unavailable"
        );

        let el_missing = click_refusal(pid, 0, true, &missing).expect("refusal");
        assert_eq!(el_missing.is_error, Some(true));
        let el_missing_body = el_missing.structured_content.expect("structured refusal");
        assert_eq!(el_missing_body["code"], "window_not_found");
        assert_eq!(el_missing_body["effect"], "refused");
        assert_eq!(el_missing_body["dispatched"], false);
        assert_eq!(el_missing_body["window_id"], 0);

        let el_mismatch = click_refusal(42, 122, true, &mismatch).expect("refusal");
        assert_eq!(el_mismatch.is_error, Some(true));
        let el_mismatch_body = el_mismatch.structured_content.expect("structured refusal");
        assert_eq!(el_mismatch_body["code"], "window_pid_mismatch");
        assert_eq!(el_mismatch_body["owner_pid"], 99);
        assert_eq!(el_mismatch_body["window_id"], 122);

        assert!(click_refusal(42, 7, true, &anyhow::anyhow!("window never focused")).is_none());
    }

    #[test]
    fn hit_test_press_result_propagates_changes_and_lifts_web_noop_on_new_window() {
        use crate::window_change_detector::Changes;

        let text_of = |result: &ToolResult| {
            serde_json::to_value(result).expect("serializable tool result")["content"][0]["text"]
                .as_str()
                .expect("text result")
                .to_owned()
        };

        let quiet = hit_test_press_result(&HitTestPress::Acted, false, &Changes::no_change());
        assert_eq!(
            text_of(&quiet),
            "✅ PX hit-test pressed the background element via AX."
        );
        let structured = quiet.structured_content.as_ref().expect("structured");
        assert_eq!(structured["path"], "ax");
        assert_eq!(structured["verified"], false);
        assert_eq!(structured["effect"], "unverifiable");
        assert!(structured.get("new_windows").is_none());

        let fg_changed = Changes {
            foreground_changed: true,
            ..Changes::no_change()
        };
        let fg_result = hit_test_press_result(&HitTestPress::Acted, false, &fg_changed);
        assert!(text_of(&fg_result).ends_with(&fg_changed.result_suffix()));
        assert!(text_of(&fg_result).contains("different app to become frontmost"));

        let opened = Changes {
            new_windows: vec![window(11)],
            ..Changes::no_change()
        };
        let opened_result = hit_test_press_result(&HitTestPress::Acted, false, &opened);
        assert!(text_of(&opened_result).ends_with(&opened.result_suffix()));
        assert_eq!(
            opened_result.structured_content.as_ref().unwrap()["new_windows"][0]["window_id"],
            11
        );

        let earlier = Changes {
            earlier_new_windows: vec![window(12)],
            ..Changes::no_change()
        };
        let focused = hit_test_press_result(&HitTestPress::Acted, true, &earlier);
        let focused_text = text_of(&focused);
        assert!(focused_text.starts_with("✅ PX hit-test focused the background element via AX."));
        assert!(focused_text.ends_with(&earlier.result_suffix()));
        let focused_structured = focused.structured_content.as_ref().unwrap();
        assert!(focused_structured.get("new_windows").is_none());
        assert_eq!(
            focused_structured["earlier_new_windows"][0]["window_id"],
            12
        );

        let popup = HitTestPress::WebPopupItem {
            role: "AXMenuItem".to_owned(),
            unchanged: true,
        };
        let popup_quiet = hit_test_press_result(&popup, false, &Changes::no_change());
        assert!(text_of(&popup_quiet).contains(BACKGROUND_WEB_NOOP_NOTE));
        assert_eq!(
            popup_quiet.structured_content.as_ref().unwrap()["effect"],
            "suspected_noop"
        );
        assert_eq!(
            popup_quiet.structured_content.as_ref().unwrap()["escalation"]["recommended"],
            "foreground"
        );

        let popup_earlier = hit_test_press_result(&popup, false, &earlier);
        assert!(text_of(&popup_earlier).contains(BACKGROUND_WEB_NOOP_NOTE));
        assert!(text_of(&popup_earlier).ends_with(&earlier.result_suffix()));
        assert_eq!(
            popup_earlier.structured_content.as_ref().unwrap()["effect"],
            "suspected_noop"
        );

        let popup_opened = hit_test_press_result(&popup, false, &opened);
        let popup_opened_text = text_of(&popup_opened);
        assert!(!popup_opened_text.contains(BACKGROUND_WEB_NOOP_NOTE));
        assert!(popup_opened_text.ends_with(&opened.result_suffix()));
        let popup_opened_structured = popup_opened.structured_content.as_ref().unwrap();
        assert_eq!(popup_opened_structured["effect"], "unverifiable");
        assert!(popup_opened_structured.get("escalation").is_none());
        assert_eq!(popup_opened_structured["new_windows"][0]["window_id"], 11);
    }

    #[test]
    fn effective_prior_front_preserves_user_app_after_target_focus_steal() {
        assert_eq!(
            effective_prior_front(Some(10), Some(42), 42),
            Some(10),
            "do not overwrite prior frontmost with the target that stole focus"
        );
        assert_eq!(effective_prior_front(Some(10), Some(10), 42), Some(10));
        assert_eq!(
            effective_prior_front(Some(10), Some(99), 42),
            Some(99),
            "preserve a switch to a different app"
        );
        assert_eq!(effective_prior_front(Some(42), Some(42), 42), Some(42));
        assert_eq!(effective_prior_front(None, Some(42), 42), Some(42));
        assert_eq!(effective_prior_front(Some(10), None, 42), None);
    }

    #[test]
    fn pixel_suppress_known_front_drops_cached_front_after_hit_test_fallthrough() {
        assert_eq!(
            pixel_suppress_known_front(false, Some(10), Some(10), Some(Some(10)), false),
            Some(Some(10))
        );
        assert_eq!(
            pixel_suppress_known_front(false, None, None, Some(None), false),
            Some(None)
        );
        // Failed AX hit-test fallthrough forces a live frontmost read even when
        // restore_to happens to equal current_front.
        assert_eq!(
            pixel_suppress_known_front(true, Some(10), Some(10), Some(Some(10)), false),
            None
        );
        // Distinct restore_to (target stole focus) forces a live frontmost read.
        assert_eq!(
            pixel_suppress_known_front(true, Some(10), Some(42), Some(Some(42)), false),
            None
        );
        assert_eq!(
            pixel_suppress_known_front(false, Some(10), Some(42), Some(Some(42)), false),
            None
        );
        // Focus-without-raise mutation also clears known_front.
        assert_eq!(
            pixel_suppress_known_front(false, Some(10), Some(10), Some(Some(10)), true),
            None
        );
    }

    #[test]
    fn link_click_routes_to_pixel_only_for_confirmed_press_without_axpress() {
        let empty: Vec<String> = vec![];
        let menu_only = vec!["AXShowMenu".to_owned()];
        let press = vec!["AXPress".to_owned()];
        let press_and_menu = vec!["AXShowMenu".to_owned(), "AXPress".to_owned()];
        let custom = vec!["Name:Open\nTarget:0x0\nSelector:(null)".to_owned()];

        for action in ["press", "click", "AXPress"] {
            assert!(
                should_route_link_click_to_pixel(action, "left", "AXLink", &empty, true),
                "{action} on actionless AXLink"
            );
            assert!(
                should_route_link_click_to_pixel(action, "left", "AXLink", &menu_only, true),
                "{action} on menu-only AXLink"
            );
            assert!(
                should_route_link_click_to_pixel(action, "left", "AXLink", &custom, true),
                "{action} on custom-only AXLink"
            );
            assert!(
                !should_route_link_click_to_pixel(action, "left", "AXLink", &press, true),
                "{action} on pressable AXLink stays on AXPress"
            );
            assert!(!should_route_link_click_to_pixel(
                action,
                "left",
                "AXLink",
                &press_and_menu,
                true
            ));
            assert!(
                !should_route_link_click_to_pixel(action, "left", "AXLink", &empty, false),
                "{action} with unconfirmed action read fails closed"
            );
            // Right-button press aliases rewrite to show_menu and never route to a left pixel click.
            let rewritten = resolve_element_click_action("right", action.to_owned());
            assert_eq!(rewritten, "show_menu", "right + {action}");
            assert!(!should_route_link_click_to_pixel(
                &rewritten, "right", "AXLink", &empty, true
            ));
            assert!(!should_route_link_click_to_pixel(
                action, "right", "AXLink", &empty, true
            ));
            assert_eq!(
                resolve_element_click_action("left", action.to_owned()),
                action
            );
        }
        assert_eq!(resolve_element_click_action("right", "open".into()), "open");
        assert_eq!(
            resolve_element_click_action("right", "show_menu".into()),
            "show_menu"
        );

        // Middle-click, non-left buttons, non-press actions, and other roles stay on their own paths.
        for button in ["right", "middle", ""] {
            assert!(
                !should_route_link_click_to_pixel("press", button, "AXLink", &empty, true),
                "button={button} must not reroute to left pixel click"
            );
        }
        for action in ["show_menu", "right_click", "open", "confirm", "pick"] {
            assert!(
                !should_route_link_click_to_pixel(action, "left", "AXLink", &empty, true),
                "{action} must not reroute to left pixel click"
            );
        }
        for role in ["AXButton", "AXStaticText", "AXTextField", "AXGroup"] {
            assert!(
                !should_route_link_click_to_pixel("press", "left", role, &empty, true),
                "{role}"
            );
        }
    }

    #[test]
    fn element_originated_pixel_clicks_skip_background_ax_hit_test() {
        let none: Vec<String> = vec![];
        let cmd = vec!["cmd".to_owned()];
        assert!(should_run_px_hit_test(false, "left", 1, &none));
        assert!(!should_run_px_hit_test(true, "left", 1, &none));
        assert!(!should_run_px_hit_test(false, "right", 1, &none));
        assert!(!should_run_px_hit_test(false, "left", 2, &none));
        assert!(!should_run_px_hit_test(false, "left", 1, &cmd));
    }

    #[test]
    fn pixel_target_window_prefers_covering_sheet_own_id() {
        use crate::ax::exact_target::AxWindowId;
        assert_eq!(pixel_target_window_id(10, None), 10);
        assert_eq!(pixel_target_window_id(10, Some(AxWindowId::window(10))), 10);
        // Token read from parent window 10 targeting a link inside attached sheet 20.
        assert_eq!(
            pixel_target_window_id(10, Some(AxWindowId::sheet(20, 10))),
            20
        );
        // Token read directly from sheet 20 stays on sheet 20.
        assert_eq!(
            pixel_target_window_id(20, Some(AxWindowId::sheet(20, 10))),
            20
        );
        // Nested sheet 30 inside sheet 20 inside window 10.
        assert_eq!(
            pixel_target_window_id(10, Some(AxWindowId::nested_sheet(30, 20, 10))),
            30
        );
        assert_eq!(
            pixel_target_window_id(20, Some(AxWindowId::nested_sheet(30, 20, 10))),
            30
        );
        // Unrelated window or zero id never overrides requested window.
        assert_eq!(pixel_target_window_id(10, Some(AxWindowId::window(99))), 10);
        assert_eq!(
            pixel_target_window_id(10, Some(AxWindowId::sheet(0, 10))),
            10
        );
    }

    #[test]
    fn a_rectangle_holds_its_origin_but_not_its_far_edges() {
        let window = [200.0, 120.0, 440.0, 172.0];
        assert!(holds(window, (350.0, 200.0)));
        assert!(holds(window, (200.0, 120.0)));
        // Negative origin on a secondary display.
        assert!(holds([-1000.0, -200.0, 400.0, 300.0], (-900.0, -50.0)));
        for outside in [
            (199.9, 200.0),
            (640.0, 200.0),
            (350.0, 119.9),
            (350.0, 292.0),
            (f64::NAN, 200.0),
            (350.0, f64::INFINITY),
        ] {
            assert!(!holds(window, outside), "{outside:?}");
        }
        assert!(!holds([f64::NAN, 120.0, 440.0, 172.0], (350.0, 200.0)));
        assert!(!holds([200.0, 120.0, 0.0, 172.0], (200.0, 200.0)));
    }

    #[test]
    fn pixel_click_origin_label_message_and_element_refusals_preserve_contracts() {
        assert_eq!(
            format_element_origin_label(3, "AXLink", Some("Manage Hide My Email..."), None),
            "[3] AXLink \"Manage Hide My Email...\""
        );
        assert_eq!(
            format_element_origin_label(3, "AXLink", None, Some("Opens settings")),
            "[3] AXLink \"Opens settings\""
        );
        assert_eq!(
            format_element_origin_label(3, "AXLink", Some(""), None),
            "[3] AXLink"
        );

        let msg = format_pixel_click_message(
            "click",
            "to pid 42",
            Some("[3] AXLink \"Manage Hide My Email...\""),
            PixelClickRoute::BackgroundPid,
        );
        assert!(msg.contains("at [3] AXLink \"Manage Hide My Email...\" center"));
        assert!(msg.contains("element advertises no AXPress"));
        assert!(msg.contains("not driver-verified"));

        let raw_msg =
            format_pixel_click_message("click", "to pid 42", None, PixelClickRoute::BackgroundPid);
        assert!(!raw_msg.contains("element advertises no AXPress"));

        let sheet_err = anyhow::Error::new(StaleTarget::SheetBlocked).context("wrapped");
        let sheet = click_refusal(42, 7, true, &sheet_err).expect("sheet refusal");
        assert_eq!(
            sheet.structured_content.unwrap()["refusal"]["code"],
            "stale_element_token"
        );

        let id_err = anyhow::Error::new(StaleTarget::IdentityChanged).context("wrapped");
        let id = click_refusal(42, 7, false, &id_err).expect("identity refusal");
        assert_eq!(
            id.structured_content.unwrap()["refusal"]["code"],
            "stale_element_token"
        );

        let disabled_err = anyhow::Error::new(crate::input::ax_actions::ElementDisabled {
            action: "AXPress".into(),
        })
        .context("wrapped");
        let disabled = click_refusal(42, 7, true, &disabled_err).expect("disabled refusal");
        assert_eq!(
            disabled.structured_content.unwrap()["code"],
            "element_disabled"
        );

        let text = |result: &ToolResult| match &result.content[0] {
            cua_driver_core::protocol::Content::Text { text, .. } => text.clone(),
            _ => panic!("expected text ToolResult"),
        };

        let hidden_err = anyhow::Error::new(LinkPointRefusal::NotVisible(
            "click: [3] AXLink is not visible".into(),
        ))
        .context("wrapped");
        let hidden = click_refusal(42, 7, true, &hidden_err).expect("hidden link refusal");
        assert_eq!(hidden.is_error, Some(true));
        assert_eq!(text(&hidden), "click: [3] AXLink is not visible");

        let missing_win_err = anyhow::Error::new(LinkPointRefusal::WindowNotFound { window_id: 7 });
        assert!(click_refusal(42, 7, true, &missing_win_err).is_some());

        assert!(click_refusal(42, 7, false, &anyhow::anyhow!("other")).is_none());
    }

    #[test]
    fn resolve_link_point_enforces_scroll_viewport_inside_window_bounds() {
        #[derive(Clone, Copy)]
        struct Node {
            parent: Option<usize>,
            role: Option<&'static str>,
            rect: Option<[f64; 4]>,
        }
        // Window is [100, 100, 400, 400] (screen x: 100..500, y: 100..500).
        // Toolbar occupies y: 100..160, footer occupies y: 440..500.
        // Outer scroll area: [100, 160, 400, 280] (y: 160..440).
        // Inner scroll area: [120, 200, 200, 180] (x: 120..320, y: 200..380).
        // WebArea: [100, 160, 400, 240] (y: 160..400).
        let window_bounds = crate::windows::WindowBounds {
            x: 100.0,
            y: 100.0,
            width: 400.0,
            height: 400.0,
        };
        let tree = [
            // 0: AXWindow
            Node {
                parent: None,
                role: Some("AXWindow"),
                rect: Some([100.0, 100.0, 400.0, 400.0]),
            },
            // 1: AXScrollArea (outer)
            Node {
                parent: Some(0),
                role: Some("AXScrollArea"),
                rect: Some([100.0, 160.0, 400.0, 280.0]),
            },
            // 2: AXGroup with small rect (must NOT clip — not a scroll/web area)
            Node {
                parent: Some(1),
                role: Some("AXGroup"),
                rect: Some([100.0, 160.0, 10.0, 10.0]),
            },
            // 3: AXStaticText
            Node {
                parent: Some(2),
                role: Some("AXStaticText"),
                rect: None,
            },
            // 4: AXLink under single scroll area
            Node {
                parent: Some(3),
                role: Some("AXLink"),
                rect: None,
            },
            // 5: AXScrollArea (inner)
            Node {
                parent: Some(1),
                role: Some("AXScrollArea"),
                rect: Some([120.0, 200.0, 200.0, 180.0]),
            },
            // 6: AXLink under nested scroll areas
            Node {
                parent: Some(5),
                role: Some("AXLink"),
                rect: None,
            },
            // 7: AXScrollArea without a frame (must be skipped)
            Node {
                parent: Some(0),
                role: Some("AXScrollArea"),
                rect: None,
            },
            // 8: AXLink under frameless scroll area
            Node {
                parent: Some(7),
                role: Some("AXLink"),
                rect: None,
            },
            // 9: AXWebArea
            Node {
                parent: Some(0),
                role: Some("AXWebArea"),
                rect: Some([100.0, 160.0, 400.0, 240.0]),
            },
            // 10: AXLink under AXWebArea
            Node {
                parent: Some(9),
                role: Some("AXLink"),
                rect: None,
            },
            // 11: AXSheet inside outer AXScrollArea (walk must stop at AXSheet)
            Node {
                parent: Some(1),
                role: Some("AXSheet"),
                rect: None,
            },
            // 12: AXLink inside AXSheet
            Node {
                parent: Some(11),
                role: Some("AXLink"),
                rect: None,
            },
            // 13: AXScrollArea that extends beyond outer scroll area (y: 120..460)
            Node {
                parent: Some(1),
                role: Some("AXScrollArea"),
                rect: Some([100.0, 120.0, 400.0, 340.0]),
            },
            // 14: AXLink under inner-wider scroll area (outer clips y=140 and y=450)
            Node {
                parent: Some(13),
                role: Some("AXLink"),
                rect: None,
            },
        ];
        let resolve = |link: usize, center: Option<(f64, f64)>| {
            resolve_link_point_with(
                "[1] AXLink \"Docs\"",
                7,
                center,
                Some(window_bounds.clone()),
                |pt| {
                    find_clipping_viewport(
                        std::iter::successors(tree[link].parent, |&id: &usize| tree[id].parent),
                        pt,
                        |&id| tree[id].role.map(str::to_owned),
                        |&id| tree[id].rect,
                    )
                },
            )
        };

        let refusal = |link, center| resolve(link, center).expect_err("must refuse").to_string();

        // Visible inside scroll area succeeds and returns both screen and window-local coords.
        assert_eq!(
            resolve(4, Some((250.0, 250.0))),
            Ok(Aim::in_window(7, (250.0, 250.0), (150.0, 150.0)))
        );
        // Scrolled behind toolbar (y=130) or footer (y=460) — still inside WindowBounds,
        // but clipped by enclosing AXScrollArea.
        for scrolled_out in [
            (250.0, 130.0),
            (250.0, 159.9),
            (250.0, 440.0),
            (250.0, 460.0),
        ] {
            let refused = refusal(4, Some(scrolled_out));
            assert!(
                refused.contains("outside enclosing AXScrollArea's 400×280 pt viewport"),
                "{scrolled_out:?}: {refused}"
            );
            assert!(refused.contains("Scroll it into view"), "{refused}");
        }
        // Nested scroll areas: visible in both succeeds; outside inner fails; outside outer fails.
        assert!(resolve(6, Some((200.0, 300.0))).is_ok());
        assert!(resolve(6, Some((350.0, 300.0))).is_err());
        assert!(resolve(14, Some((200.0, 140.0))).is_err());
        assert!(resolve(14, Some((200.0, 450.0))).is_err());
        // Frameless scroll area is skipped.
        assert!(resolve(8, Some((250.0, 130.0))).is_ok());
        // AXWebArea clips scrolled-out links.
        assert!(resolve(10, Some((250.0, 300.0))).is_ok());
        assert!(refusal(10, Some((250.0, 420.0))).contains("outside enclosing AXWebArea's"));
        // Walk stops at AXSheet boundary.
        assert!(resolve(12, Some((250.0, 130.0))).is_ok());
        // Missing center, missing window, and outside window bounds refuse cleanly.
        assert!(refusal(4, None).contains("no resolvable on-screen center"));
        assert!(refusal(4, Some((f64::NAN, 250.0))).contains("no resolvable on-screen center"));
        assert_eq!(
            resolve_link_point_with("[1] AXLink", 7, Some((250.0, 250.0)), None, |_| None),
            Err(LinkPointRefusal::WindowNotFound { window_id: 7 })
        );
        let outside = refusal(4, Some((50.0, 250.0)));
        assert!(
            outside.contains("(-50.0, 150.0) pt lies outside window 7's"),
            "{outside}"
        );
    }

    #[test]
    fn pre_click_snapshot_reuses_single_capture_and_keeps_structured_refusals() {
        use cua_driver_core::background_input::{
            decide_background_input, BackgroundInputDecision, BackgroundTargetFacts,
            ElementAncestry, ExactWindowTarget, WindowServerOwnership,
        };

        let make_desc = |window_id, pid, layer, title: &str| crate::windows::WindowDescription {
            window_id,
            pid,
            app_name: "App".into(),
            title: title.into(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            layer,
            is_on_screen: true,
            alpha: 1.0,
        };

        let mut cache = crate::windows::OnScreenWindows::default();
        let mut captures = 0usize;
        let first_slice = cache.get_or_capture_with(|| {
            captures += 1;
            vec![make_desc(1, 10, 0, "Front"), make_desc(2, 42, 0, "Target")]
        });
        assert!(stacked(first_slice).covered(42, 2));
        let reused = cache.as_deref().expect("snapshot remains cached");
        assert!(!stacked(reused).raised(42, 10));
        assert_eq!(
            crate::windows::frontmost_visible_layer0_window_id(reused, 10),
            Some(1)
        );
        assert_eq!(captures, 1);

        // Clearing across a sleeping/mutating boundary forces a fresh capture.
        cache.clear();
        let refreshed = cache.get_or_capture_with(|| {
            captures += 1;
            vec![make_desc(9, 42, 101, ""), make_desc(2, 42, 0, "Target")]
        });
        assert_eq!(captures, 2);

        // Structured refusal for same-app popup occlusion from shared snapshot.
        let popup_refusal =
            crate::tools::own_popup_refusal(42, 2, 50.0, 50.0, &refreshed[0], Some(2));
        let popup_body = popup_refusal
            .structured_content
            .expect("structured refusal");
        assert_eq!(popup_body["code"], "target_occluded");
        assert_eq!(popup_body["effect"], "refused");
        assert_eq!(popup_body["covering_window"], 9);

        // Structured refusal for off-Space background target.
        let off_space_facts = BackgroundTargetFacts {
            window_server: WindowServerOwnership::SamePid,
            ax_window_present: false,
            target_minimized: None,
            app_hidden: Some(false),
            competing_keyboard_destinations: 0,
            element: ElementAncestry::NotAddressed,
            screen_locked: false,
            locked_on_screen_siblings: None,
            app_unresponsive: false,
        };
        let BackgroundInputDecision::Refuse(refusal) = decide_background_input(
            ExactWindowTarget {
                pid: 42,
                window_id: 2,
            },
            &off_space_facts,
            BackgroundAction::WindowPointer,
        ) else {
            panic!("off-Space target must refuse");
        };
        let off_space_body = crate::tools::background_refusal_result(42, 2, &refusal)
            .structured_content
            .expect("structured refusal");
        assert_eq!(off_space_body["code"], "off_space_or_ax_unresolved");
        assert_eq!(off_space_body["effect"], "refused");

        // Structured refusal for missing window on px_frame resolution.
        let px_missing_body = crate::tools::px_frame::refusal(
            &crate::tools::px_frame::PxFrameError::WindowNotFound { window_id: 2 },
        )
        .structured_content
        .expect("structured refusal");
        assert_eq!(px_missing_body["code"], "px_window_not_found");

        // Structured refusal for missing / foreign-PID foreground targets.
        let missing_err: anyhow::Error = crate::input::skylight::check_window_owner_from(
            42,
            2,
            crate::windows::WindowOwner::Unknown,
        )
        .unwrap_err()
        .into();
        let missing_body =
            pixel_click_error(42, 2, PixelClickRoute::ForegroundHid, "click", &missing_err)
                .structured_content
                .expect("structured refusal");
        assert_eq!(missing_body["code"], "window_not_found");

        let mismatch_err: anyhow::Error = crate::input::skylight::check_window_owner_from(
            42,
            2,
            crate::windows::WindowOwner::ForeignPid {
                owner_pid: 99,
                owner_app_name: "Other".into(),
            },
        )
        .unwrap_err()
        .into();
        let mismatch_body = pixel_click_error(
            42,
            2,
            PixelClickRoute::ForegroundHid,
            "click",
            &mismatch_err,
        )
        .structured_content
        .expect("structured refusal");
        assert_eq!(mismatch_body["code"], "window_pid_mismatch");
    }

    #[test]
    fn click_timings_serialize_and_gate_slow_warning() {
        let fast = ClickTimings {
            aim: 4,
            aim_px_frame: 3,
            aim_gate: 2,
            aim_gate_gathers: 1,
            aim_px_source: Some("cached"),
            aim_px_desc_source: None,
            aim_gate_ax_ms: None,
            aim_gate_lock_ms: None,
            aim_gate_stop: None,
            overlay: 1,
            menu_check: 2,
            hit_test: 8,
            popup_and_route: 3,
            prefocus: 2,
            focus_enter: 5,
            deliver: 6,
            focus_restore: 51,
            watch_detect: 1,
            total: SLOW_CLICK_LOG_MS,
        };
        assert!(!should_log_slow_click_timings(&fast));
        let rendered = serde_json::to_value(fast).expect("serialize click timings");
        assert_eq!(rendered["aim"], 4);
        assert_eq!(rendered["aim_px_frame"], 3);
        assert_eq!(rendered["aim_gate"], 2);
        assert_eq!(rendered["aim_gate_gathers"], 1);
        assert_eq!(rendered["aim_px_source"], "cached");
        assert_eq!(rendered["overlay"], 1);
        assert_eq!(rendered["popup_and_route"], 3);
        assert_eq!(rendered["prefocus"], 2);
        assert_eq!(rendered["focus_enter"], 5);
        assert_eq!(rendered["deliver"], 6);
        assert_eq!(rendered["focus_restore"], 51);
        assert_eq!(rendered["watch_detect"], 1);
        assert_eq!(rendered["total"], SLOW_CLICK_LOG_MS);

        for (source, expected) in [
            (super::super::px_frame::PxFrameSource::Cached, "cached"),
            (super::super::px_frame::PxFrameSource::Computed, "computed"),
            (super::super::px_frame::PxFrameSource::Captured, "captured"),
        ] {
            let v = serde_json::to_value(ClickTimings {
                aim_px_source: Some(source.as_str()),
                ..fast
            })
            .expect("serialize click timings source");
            assert_eq!(v["aim_px_source"], expected);
        }

        let no_source =
            serde_json::to_value(ClickTimings::default()).expect("serialize default click timings");
        assert!(no_source.get("aim_px_source").is_none());

        let slow = ClickTimings {
            total: SLOW_CLICK_LOG_MS + 1,
            ..fast
        };
        assert!(should_log_slow_click_timings(&slow));
    }

    #[tokio::test]
    async fn background_aim_skips_ax_prespawn_for_invalid_pid_or_unowned_window() {
        use super::super::px_frame::PxFrameSource;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        for (pid, cached_owner) in [(0, Some(0)), (-1, Some(-1)), (42, None), (42, Some(99))] {
            let spawned = Arc::new(AtomicBool::new(false));
            let spawned_flag = Arc::clone(&spawned);
            let (res, _, ax_wait) = run_with_optional_pregather::<u32, (), (), &'static str>(
                pid,
                cached_owner,
                move |_| {
                    spawned_flag.store(true, Ordering::SeqCst);
                    tokio::spawn(async { 7 })
                },
                async { Ok(()) },
                |()| Ok(((), PxFrameSource::Cached)),
            )
            .await;
            assert!(
                !spawned.load(Ordering::SeqCst),
                "pid={pid} owner={cached_owner:?}"
            );
            assert_eq!(res, Ok(((), PxFrameSource::Cached, None)));
            assert_eq!(ax_wait, 0);
        }
    }

    #[tokio::test]
    async fn background_aim_does_not_wait_on_ax_for_px_error_rejection_or_captured_frame() {
        use super::super::px_frame::PxFrameSource;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::time::Duration;

        struct ReleaseOnDrop(Option<std::sync::mpsc::Sender<()>>);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }

        // Case 1: `px_fut` returns Err -> returns immediately without waiting on a blocked
        // `spawn_blocking` AX gather.
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_guard = ReleaseOnDrop(Some(release_tx));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let finished = Arc::new(AtomicBool::new(false));
        let finished_flag = Arc::clone(&finished);
        let (res, _, _) = tokio::time::timeout(
            Duration::from_secs(2),
            run_with_optional_pregather::<u32, (), (), &'static str>(
                42,
                Some(42),
                move |_| {
                    tokio::task::spawn_blocking(move || {
                        let _ = started_tx.send(());
                        let _ = release_rx.recv();
                        finished_flag.store(true, Ordering::SeqCst);
                        1
                    })
                },
                async move {
                    let _ = started_rx.await;
                    Err("window_not_found")
                },
                |()| Ok(((), PxFrameSource::Cached)),
            ),
        )
        .await
        .expect("px error must not wait for blocked AX task");
        assert_eq!(res, Err("window_not_found"));
        assert!(!finished.load(Ordering::SeqCst));
        drop(release_guard);

        // Case 2: `admit` (`capture_bindings` / `refuse_outside`) returns Err -> does not wait.
        let finished = Arc::new(AtomicBool::new(false));
        let finished_flag = Arc::clone(&finished);
        let (_hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
        let (res, _, _) = tokio::time::timeout(
            Duration::from_secs(2),
            run_with_optional_pregather::<u32, (), (), &'static str>(
                42,
                Some(42),
                move |_| {
                    tokio::spawn(async move {
                        let _ = hold_rx.await;
                        finished_flag.store(true, Ordering::SeqCst);
                        2
                    })
                },
                async { Ok(()) },
                |()| Err("refuse_outside"),
            ),
        )
        .await
        .expect("admit error must not wait for blocked AX task");
        assert_eq!(res, Err("refuse_outside"));
        assert!(!finished.load(Ordering::SeqCst));

        // Case 3: `PxFrameSource::Captured` -> drops AX handle without waiting, returns None.
        let finished = Arc::new(AtomicBool::new(false));
        let finished_flag = Arc::clone(&finished);
        let (_hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
        let (res, _, _) = tokio::time::timeout(
            Duration::from_secs(2),
            run_with_optional_pregather::<u32, (), &'static str, &'static str>(
                42,
                Some(42),
                move |_| {
                    tokio::spawn(async move {
                        let _ = hold_rx.await;
                        finished_flag.store(true, Ordering::SeqCst);
                        3
                    })
                },
                async { Ok(()) },
                |()| Ok(("ok", PxFrameSource::Captured)),
            ),
        )
        .await
        .expect("captured frame must not wait for blocked AX task");
        assert_eq!(res, Ok(("ok", PxFrameSource::Captured, None)));
        assert!(!finished.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn background_aim_awaits_and_validates_pregathered_ax_when_usable() {
        use super::super::px_frame::PxFrameSource;

        for source in [PxFrameSource::Cached, PxFrameSource::Computed] {
            let (res, _, _) = run_with_optional_pregather::<u32, (), (), &'static str>(
                42,
                Some(42),
                |_| tokio::spawn(async { 99 }),
                async { Ok(()) },
                |()| Ok(((), source)),
            )
            .await;
            assert_eq!(res, Ok(((), source, Some(99))));
        }

        let make_pre = || super::super::PreGatheredAx {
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
            epoch: 10,
            windows_epoch: 20,
            started: std::time::Instant::now(),
            ipc_stop: None,
            lock_probe_timed_out: false,
            ax_ms: 0,
            lock_ms: 0,
        };
        assert!(usable_pregathered_ax(PxFrameSource::Cached, make_pre(), true, 10, 20).is_some());
        assert!(usable_pregathered_ax(PxFrameSource::Computed, make_pre(), true, 10, 20).is_some());
        assert!(usable_pregathered_ax(PxFrameSource::Captured, make_pre(), true, 10, 20).is_none());
        assert!(usable_pregathered_ax(PxFrameSource::Cached, make_pre(), false, 10, 20).is_none());
        assert!(usable_pregathered_ax(PxFrameSource::Cached, make_pre(), true, 11, 20).is_none());
        assert!(usable_pregathered_ax(PxFrameSource::Cached, make_pre(), true, 10, 21).is_none());
    }

    #[tokio::test]
    async fn pending_ax_gather_aborts_task_when_dropped_mid_await() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::time::Duration;

        struct MarkDropped(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for MarkDropped {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }

        let mut done = PendingAxGather::spawn(true, |_| tokio::spawn(async { 7u32 }));
        assert_eq!(done.take_result().await, Some(7));
        assert_eq!(done.take_result().await, None);

        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel::<()>();
        let completed = Arc::new(AtomicBool::new(false));
        let completed_flag = Arc::clone(&completed);

        let mut pending = PendingAxGather::spawn(true, |_| {
            tokio::spawn(async move {
                let _guard = MarkDropped(Some(dropped_tx));
                let _ = started_tx.send(());
                std::future::pending::<()>().await;
                completed_flag.store(true, Ordering::SeqCst);
            })
        });

        started_rx.await.expect("spawned task must start");
        tokio::select! {
            biased;
            _ = pending.take_result() => panic!("pending task cannot complete"),
            _ = tokio::task::yield_now() => {}
        }
        drop(pending);

        tokio::time::timeout(Duration::from_secs(2), dropped_rx)
            .await
            .expect("dropping PendingAxGather mid-await must abort task")
            .expect("abort must drop task guard");
        assert!(!completed.load(Ordering::SeqCst));
    }

    #[test]
    fn speculative_aim_accepts_only_when_all_guards_and_ax_frame_match() {
        use super::super::px_frame::{PxFrameSource, WindowPxFrame};
        use crate::ax::exact_target::{AxBackgroundFacts, AxGatherOutcome};
        use crate::windows::WindowBounds;

        let bounds = WindowBounds {
            x: 100.0,
            y: 200.0,
            width: 800.0,
            height: 600.0,
        };
        let make_output = || SpeculativeWorkerOutput {
            frame: WindowPxFrame {
                bounds: bounds.clone(),
                scale: 2.0,
                native_size: (1600, 1200),
            },
            source: PxFrameSource::Cached,
            started: std::time::Instant::now(),
            outcome: AxGatherOutcome {
                ax: AxBackgroundFacts {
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
                ax_target_exact: true,
                target_frame: Some([100.5, 199.5, 800.0, 600.0]),
                ipc_stop: None,
                lock_probe_timed_out: false,
                ax_ms: 4,
                lock_ms: 0,
            },
            after_connected: true,
            after_epoch: 10,
            after_windows_epoch: 20,
            after_obs_gen: Some(7),
            after_token: (3, 9),
        };

        let accepted = evaluate_speculative_run(
            Ok(SpeculativeRun::Evaluated {
                frame_ms: 2,
                output: Box::new(make_output()),
            }),
            &bounds,
            10,
            20,
            7,
            (3, 9),
            9,
        );
        match accepted {
            SpeculativeDecision::Accepted {
                source,
                px_ms,
                gate_ms,
                ..
            } => {
                assert_eq!(source, PxFrameSource::Cached);
                assert_eq!(px_ms, 2);
                assert_eq!(gate_ms, 7);
                assert_eq!(px_ms + gate_ms, 9);
            }
            SpeculativeDecision::Fallback { .. } => panic!("expected speculative acceptance"),
        }

        type Mutator = Box<dyn Fn(&mut SpeculativeWorkerOutput)>;
        let cases: Vec<(&str, Mutator)> = vec![
            (
                "frame_mismatch",
                Box::new(|o| o.outcome.target_frame = Some([102.0, 200.0, 800.0, 600.0])),
            ),
            ("frame_missing", Box::new(|o| o.outcome.target_frame = None)),
            ("epoch_bump", Box::new(|o| o.after_epoch = 11)),
            (
                "windows_epoch_bump",
                Box::new(|o| o.after_windows_epoch = 21),
            ),
            ("disconnected", Box::new(|o| o.after_connected = false)),
            ("obs_gen_change", Box::new(|o| o.after_obs_gen = Some(8))),
            ("token_change", Box::new(|o| o.after_token = (4, 9))),
            ("not_exact", Box::new(|o| o.outcome.ax_target_exact = false)),
            (
                "minimized_unknown",
                Box::new(|o| o.outcome.ax.target_minimized = None),
            ),
            (
                "minimized_true",
                Box::new(|o| o.outcome.ax.target_minimized = Some(true)),
            ),
            (
                "hidden_unknown",
                Box::new(|o| o.outcome.ax.app_hidden = None),
            ),
            (
                "hidden_true",
                Box::new(|o| o.outcome.ax.app_hidden = Some(true)),
            ),
            (
                "absent",
                Box::new(|o| o.outcome.ax.ax_window_present = false),
            ),
            (
                "unresponsive",
                Box::new(|o| o.outcome.ax.app_unresponsive = true),
            ),
            (
                "screen_locked",
                Box::new(|o| o.outcome.ax.screen_locked = true),
            ),
            (
                "lock_timeout",
                Box::new(|o| o.outcome.lock_probe_timed_out = true),
            ),
            (
                "ipc_stop",
                Box::new(|o| {
                    o.outcome.ipc_stop = Some(crate::ax::responsiveness::AxIpcStop::Timeout)
                }),
            ),
        ];
        for (name, mutate) in cases {
            let mut out = make_output();
            mutate(&mut out);
            let decision = evaluate_speculative_run(
                Ok(SpeculativeRun::Evaluated {
                    frame_ms: 1,
                    output: Box::new(out),
                }),
                &bounds,
                10,
                20,
                7,
                (3, 9),
                5,
            );
            assert!(
                matches!(
                    decision,
                    SpeculativeDecision::Fallback {
                        pre: Some(_),
                        gate_err: None,
                        ..
                    }
                ),
                "case {name} must fall back with captured pre-gather"
            );
        }

        // FrameNeedsFallback yields no pre-gather; GateRunError preserves error for precedence.
        assert!(matches!(
            evaluate_speculative_run(
                Ok(SpeculativeRun::FrameNeedsFallback { frame_ms: 3 }),
                &bounds,
                10,
                20,
                7,
                (3, 9),
                3,
            ),
            SpeculativeDecision::Fallback {
                px_ms: 3,
                gate_ms: 0,
                pre: None,
                gate_err: None,
            }
        ));
        assert!(matches!(
            evaluate_speculative_run(
                Err(super::super::GateRunError::TimedOut {
                    phase: crate::ax::exact_target::GATE_PHASE_AX,
                    saw_unresponsive: true,
                }),
                &bounds,
                10,
                20,
                7,
                (3, 9),
                12,
            ),
            SpeculativeDecision::Fallback {
                gate_ms: 12,
                gate_err: Some(super::super::GateRunError::TimedOut { .. }),
                ..
            }
        ));
    }

    #[test]
    fn click_timings_new_fields_and_backend_cache_deferral() {
        use crate::tools::backend::click_defers_window_cache_invalidation;
        use crate::windows::{
            cached_window_description, invalidate_window_description_cache,
            record_window_description_for_test, InvalidateWindowCacheGuard, WindowBounds,
            WindowDescription, WINDOW_CACHE_TEST_LOCK,
        };

        let empty = serde_json::to_value(ClickTimings::default()).unwrap();
        for key in [
            "aim_px_desc_source",
            "aim_gate_ax_ms",
            "aim_gate_lock_ms",
            "aim_gate_stop",
        ] {
            assert!(empty.get(key).is_none(), "{key} omitted when None");
        }
        let mut populated = ClickTimings {
            aim_px_desc_source: Some("observer_cache"),
            ..ClickTimings::default()
        };
        apply_gate_telemetry(
            &mut populated,
            super::super::GateTelemetry {
                gathers: 1,
                ax_ms: Some(12),
                lock_ms: Some(0),
                stop: Some("ax_timeout"),
            },
        );
        let json = serde_json::to_value(populated).unwrap();
        assert_eq!(json["aim_px_desc_source"], "observer_cache");
        assert_eq!(json["aim_gate_ax_ms"], 12);
        assert_eq!(json["aim_gate_lock_ms"], 0);
        assert_eq!(json["aim_gate_stop"], "ax_timeout");

        // Only background non-desktop non-element pixel clicks defer invalidation.
        for desktop in [false, true] {
            for has_element in [false, true] {
                for foreground in [false, true] {
                    assert_eq!(
                        click_defers_window_cache_invalidation(desktop, has_element, foreground),
                        !desktop && !has_element && !foreground,
                        "desktop={desktop} has_element={has_element} foreground={foreground}"
                    );
                }
            }
        }

        let _lock = WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        invalidate_window_description_cache();
        let sample = WindowDescription {
            window_id: 9123,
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
        record_window_description_for_test(sample.clone());
        {
            let _guard = InvalidateWindowCacheGuard::on_drop();
            assert!(cached_window_description(9123).is_some());
        }
        assert!(cached_window_description(9123).is_none());

        record_window_description_for_test(sample.clone());
        {
            let _guard = InvalidateWindowCacheGuard::new();
            assert!(cached_window_description(9123).is_none());
        }

        // Exercise Native::click directly: background pixel click preserves the
        // cache across its first await point and flushes on drop/cancellation;
        // foreground pixel click flushes immediately on entry; early return on
        // wid = 0 flushes on exit.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let state = std::sync::Arc::new(ToolState::new(false, true, None));
        let make_input = |window_id: u64, foreground: bool| {
            let mut call = cua_driver_core::call::Call::parse(&serde_json::json!({
                cua_driver_core::observations::NATIVE_WINDOW_PIXELS_ARG: true,
            }));
            if foreground {
                call.delivery = cua_driver_core::delivery::DeliveryMode::Foreground;
            }
            cua_driver_core::os_backend::Input::<crate::tools::backend::Native, _> {
                call,
                action: cua_driver_core::os_backend::Click {
                    button: "left".into(),
                    count: 1,
                    modifiers: Vec::new(),
                    action: "press".into(),
                    debug_image_out: None,
                    recorded: None,
                },
                desktop: false,
                pid: 42,
                window_id: Some(window_id),
                element: cua_driver_core::element_token::ResolvedElement::None,
                point: Some((10.0, 10.0)),
            }
        };
        let os = crate::tools::backend::Native { state };
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);

        // Background pixel click with wid = u32::MAX suspends on spawn_blocking
        // while keeping unrelated entry 9123 alive; dropping the future flushes it.
        record_window_description_for_test(sample.clone());
        let _enter = rt.enter();
        {
            use cua_driver_core::os_backend::OsBackend;
            let mut fut = os.click(make_input(u64::from(u32::MAX), false));
            assert!(fut.as_mut().poll(&mut cx).is_pending());
            assert!(cached_window_description(9123).is_some());
        }
        assert!(cached_window_description(9123).is_none());

        // Foreground pixel click flushes immediately on the first poll.
        record_window_description_for_test(sample.clone());
        {
            use cua_driver_core::os_backend::OsBackend;
            let mut fut = os.click(make_input(u64::from(u32::MAX), true));
            let _ = fut.as_mut().poll(&mut cx);
            assert!(cached_window_description(9123).is_none());
        }

        // Early return on wid = 0 flushes on drop.
        record_window_description_for_test(sample);
        {
            use cua_driver_core::os_backend::OsBackend;
            let res = rt.block_on(os.click(make_input(0, false)));
            assert_eq!(res.is_error, Some(true));
        }
        assert!(cached_window_description(9123).is_none());
    }

    #[tokio::test]
    async fn overlapped_pregather_counts_only_post_px_wait_time() {
        use super::super::px_frame::PxFrameSource;
        let (ax_done_tx, ax_done_rx) = tokio::sync::oneshot::channel();
        let (res, px_ms, ax_wait_ms) = run_with_optional_pregather::<u32, (), (), &'static str>(
            42,
            Some(42),
            move |_| {
                tokio::spawn(async move {
                    let _ = ax_done_tx.send(());
                    55u32
                })
            },
            async move {
                let _ = ax_done_rx.await;
                tokio::task::yield_now().await;
                Ok(())
            },
            |()| Ok(((), PxFrameSource::Cached)),
        )
        .await;
        assert_eq!(res, Ok(((), PxFrameSource::Cached, Some(55))));
        assert!(px_ms <= 500);
        // AX finished before `px_fut`, so post-px wait is strictly zero (not the
        // overlapped AX runtime).
        assert!(ax_wait_ms < 20, "unexpected post-px wait {ax_wait_ms} ms");
    }

    #[tokio::test]
    async fn captured_frame_aborts_pregather_and_immediate_gate_succeeds_without_slot_busy() {
        use super::super::px_frame::PxFrameSource;
        use super::super::{run_gate_bounded_cancellable_on, run_gate_bounded_on, GateFlights};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{mpsc, Arc};
        use std::time::{Duration, Instant};

        let spec_started = Instant::now();
        assert_eq!(
            speculative_coop_deadline(spec_started),
            spec_started + super::super::GATE_COOPERATIVE_BUDGET
        );

        let flights = Arc::new(GateFlights::new());
        let pid = 5242;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let observed_cancel: Arc<std::sync::Mutex<Option<Arc<AtomicBool>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let observed_cancel_w = Arc::clone(&observed_cancel);
        let worker_saw_cancel = Arc::new(AtomicBool::new(false));
        let worker_saw_cancel_w = Arc::clone(&worker_saw_cancel);
        let flights_pre = Arc::clone(&flights);

        let (res, _, _) = run_with_optional_pregather(
            pid,
            Some(pid),
            move |cancel| {
                *observed_cancel_w.lock().unwrap() = Some(Arc::clone(&cancel));
                tokio::spawn(async move {
                    run_gate_bounded_cancellable_on(
                        &flights_pre,
                        pid,
                        Duration::from_secs(30),
                        cancel,
                        move |c, _, _| {
                            let _ = entered_tx.send(());
                            let _ = release_rx.recv();
                            worker_saw_cancel_w.store(c.load(Ordering::Acquire), Ordering::SeqCst);
                        },
                    )
                    .await
                })
            },
            async move {
                entered_rx.await.expect("pregather acquired gate slot");
                Ok::<_, &'static str>(())
            },
            |()| Ok(("captured", PxFrameSource::Captured)),
        )
        .await;
        assert_eq!(res, Ok(("captured", PxFrameSource::Captured, None)));
        // `PendingAxGather::drop` must have flipped the cancel flag synchronously
        // before returning, without waiting for Tokio to poll the aborted task.
        let shared_cancel = observed_cancel.lock().unwrap().clone().unwrap();
        assert!(shared_cancel.load(Ordering::Acquire));

        // Immediately running the real gate for the same PID while the cancelled
        // pre-gather worker still holds the slot waits on `Notify` and succeeds
        // cleanly once the worker exits (never `GateRunError::Busy` / `slot_busy`).
        let flights_real = Arc::clone(&flights);
        let real_gate = tokio::spawn(async move {
            run_gate_bounded_on(&flights_real, pid, Duration::from_secs(2), |_, _, _| 123u32).await
        });
        tokio::task::yield_now().await;
        let _ = release_tx.send(());
        assert_eq!(real_gate.await.unwrap(), Ok(123));
        assert!(worker_saw_cancel.load(Ordering::SeqCst));
    }
}

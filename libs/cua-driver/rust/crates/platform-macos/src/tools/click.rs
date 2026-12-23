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

use crate::ax::snapshot::{ClickTarget, RetainedElement};
use async_trait::async_trait;
use cua_driver_contract::ClickButton;
use cua_driver_core::background_input::BackgroundAction;
use cua_driver_core::desktop_state::{desktop, spawn_blocking, Dispatch};
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_legacy_click_input,
};
use serde_json::Value;
use std::sync::Arc;

use crate::apps;
use crate::ax::bindings::{
    copy_bool_attr, copy_children, copy_element_attr, copy_string_attr, element_at_screen_position,
    kAXErrorSuccess, AXUIElementPerformAction, AXUIElementRef,
};
use crate::focus_guard;
use crate::window_change_detector::WindowChangeDetector;
use core_foundation::base::{CFEqual, CFRelease, CFTypeRef, TCFType};
use cua_driver_core::security_prompt::PromptInput;

use super::pixel_route::PixelClickRoute;
use super::ToolState;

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

#[derive(Debug)]
struct SheetBlockedTarget;
impl std::fmt::Display for SheetBlockedTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("An attached sheet blocks this element, or its ancestry could not be read. Call get_window_state and target the sheet.")
    }
}
impl std::error::Error for SheetBlockedTarget {}

/// Check modal coverage and keep the web window from the same AX walk.
fn ensure_sheet_target(element: &RetainedElement) -> anyhow::Result<Option<RetainedElement>> {
    use crate::ax::exact_target::{sheet_target, SheetTarget};
    match sheet_target(element) {
        Some(SheetTarget::Clear) => Ok(None),
        Some(SheetTarget::Web(window)) => Ok(Some(window)),
        Some(SheetTarget::Blocked) | None => anyhow::bail!(SheetBlockedTarget),
    }
}

#[derive(Debug)]
struct ObservedIdentityChanged;
impl std::fmt::Display for ObservedIdentityChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(cua_driver_core::element_token::STALE_TOKEN_ERROR)
    }
}
impl std::error::Error for ObservedIdentityChanged {}

fn ensure_observed_identity(element: &RetainedElement) -> anyhow::Result<()> {
    if !element.observed_identity_is_current() {
        anyhow::bail!(ObservedIdentityChanged);
    }
    Ok(())
}

fn sheet_refusal() -> ToolResult {
    let message = SheetBlockedTarget.to_string();
    ToolResult::error(&message).with_structured(serde_json::json!({
        "status": "refused", "refusal": { "code": "stale_element_token", "message": message }
    }))
}

fn element_dispatch_refusal(
    pid: i32,
    wid: u32,
    foreground: bool,
    error: &anyhow::Error,
) -> Option<ToolResult> {
    if error.chain().any(|cause| cause.is::<SheetBlockedTarget>()) {
        return Some(sheet_refusal());
    }
    if error
        .chain()
        .any(|cause| cause.is::<ObservedIdentityChanged>())
    {
        return Some(identity_refusal());
    }
    if let Some(refusal) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<LinkPointRefusal>())
    {
        return Some(refusal.to_tool_result());
    }
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<crate::input::ax_actions::ElementDisabled>())
        .map(|disabled| super::element_disabled_result(pid, wid, disabled, foreground))
}

fn identity_refusal() -> ToolResult {
    let message = cua_driver_core::element_token::STALE_TOKEN_ERROR;
    ToolResult::error(message).with_structured(serde_json::json!({
        "status": "refused", "refusal": { "code": "stale_element_token", "message": message }
    }))
}

pub struct ClickTool {
    pub(super) state: Arc<ToolState>,
}

impl ClickTool {
    pub fn new(state: Arc<ToolState>) -> Self {
        Self { state }
    }
}

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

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

#[derive(Clone, Copy, Debug)]
struct SelectionPixelTarget {
    screen_x: f64,
    screen_y: f64,
    window_x: f64,
    window_y: f64,
}

fn selection_pixel_target(
    screen_center: (f64, f64),
    window_origin: (f64, f64),
) -> SelectionPixelTarget {
    SelectionPixelTarget {
        screen_x: screen_center.0,
        screen_y: screen_center.1,
        window_x: screen_center.0 - window_origin.0,
        window_y: screen_center.1 - window_origin.1,
    }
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
    foreground: bool,
    button: &str,
    count: usize,
    modifiers: &[String],
) -> bool {
    !from_element && !foreground && button == "left" && count == 1 && modifiers.is_empty()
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

fn window_local_in_bounds(lx: f64, ly: f64, bounds: &crate::windows::WindowBounds) -> bool {
    bounds.width.is_finite()
        && bounds.height.is_finite()
        && bounds.width > 0.0
        && bounds.height > 0.0
        && (0.0..=bounds.width).contains(&lx)
        && (0.0..=bounds.height).contains(&ly)
}

/// Convert an element's logical screen-point center into window-local logical
/// points, rejecting non-finite bounds or points outside the live window frame.
fn resolve_link_window_local(
    center: (f64, f64),
    bounds: &crate::windows::WindowBounds,
) -> Option<(f64, f64)> {
    if !bounds.x.is_finite() || !bounds.y.is_finite() {
        return None;
    }
    let lx = center.0 - bounds.x;
    let ly = center.1 - bounds.y;
    window_local_in_bounds(lx, ly, bounds).then_some((lx, ly))
}

const MAX_SCROLL_VIEWPORT_ANCESTORS: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq)]
struct ResolvedPixelPoint {
    screen_x: f64,
    screen_y: f64,
    win_local_x: f64,
    win_local_y: f64,
}

#[derive(Clone, Debug, PartialEq)]
struct ClippedByViewport {
    role: String,
    viewport: [f64; 4],
}

#[derive(Clone, Debug, PartialEq)]
enum LinkPointRefusal {
    MissingCenter {
        label: String,
    },
    WindowNotFound {
        window_id: u32,
    },
    OutsideWindow {
        label: String,
        window_id: u32,
        local_x: f64,
        local_y: f64,
        width: f64,
        height: f64,
    },
    ClippedByViewport {
        label: String,
        viewport_role: String,
        local_x: f64,
        local_y: f64,
        width: f64,
        height: f64,
    },
}

impl std::fmt::Display for LinkPointRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingCenter { label } => write!(
                f,
                "click: {label} advertises no AXPress and has no resolvable on-screen center for \
                 a coordinate click. Scroll it into view or pass x, y from a fresh \
                 get_window_state screenshot."
            ),
            Self::WindowNotFound { window_id } => {
                write!(
                    f,
                    "click: window {window_id} has no live frame to click in."
                )
            }
            Self::OutsideWindow {
                label,
                window_id,
                local_x,
                local_y,
                width,
                height,
            } => write!(
                f,
                "click: {label} center ({local_x:.1}, {local_y:.1}) pt lies outside window \
                 {window_id}'s {width:.0}×{height:.0} pt frame; coordinate click refused. Scroll \
                 it into view or re-snapshot with get_window_state."
            ),
            Self::ClippedByViewport {
                label,
                viewport_role,
                local_x,
                local_y,
                width,
                height,
            } => write!(
                f,
                "click: {label} center ({local_x:.1}, {local_y:.1}) pt lies outside enclosing \
                 {viewport_role}'s {width:.0}×{height:.0} pt viewport; coordinate click refused. \
                 Scroll it into view or re-snapshot with get_window_state."
            ),
        }
    }
}

impl std::error::Error for LinkPointRefusal {}

impl LinkPointRefusal {
    fn to_tool_result(&self) -> ToolResult {
        match self {
            Self::WindowNotFound { window_id } => {
                super::px_frame::refusal(&super::px_frame::PxFrameError::WindowNotFound {
                    window_id: *window_id,
                })
            }
            Self::MissingCenter { .. }
            | Self::OutsideWindow { .. }
            | Self::ClippedByViewport { .. } => ToolResult::error(self.to_string()),
        }
    }
}

fn is_scroll_viewport_role(role: &str) -> bool {
    matches!(role, "AXScrollArea" | "AXWebArea")
}

fn point_in_viewport((x, y): (f64, f64), [rx, ry, rw, rh]: [f64; 4]) -> bool {
    x.is_finite()
        && y.is_finite()
        && rx.is_finite()
        && ry.is_finite()
        && rw.is_finite()
        && rh.is_finite()
        && rw > 0.0
        && rh > 0.0
        && x >= rx
        && x < rx + rw
        && y >= ry
        && y < ry + rh
}

/// Walk `AXParent` up to `AXWindow`/`AXSheet`/`AXApplication` (bounded) and
/// return the first enclosing `AXScrollArea` or `AXWebArea` with a valid frame
/// that does not contain `point`.
fn find_clipping_viewport<E>(
    start: &E,
    point: (f64, f64),
    mut parent: impl FnMut(&E) -> Option<E>,
    mut role: impl FnMut(&E) -> Option<String>,
    mut rect: impl FnMut(&E) -> Option<[f64; 4]>,
    mut same: impl FnMut(&E, &E) -> bool,
) -> Option<ClippedByViewport> {
    let mut visited: Vec<E> = Vec::new();
    let mut next = parent(start);
    for _ in 0..MAX_SCROLL_VIEWPORT_ANCESTORS {
        let current = next?;
        if same(start, &current) || visited.iter().any(|seen| same(seen, &current)) {
            break;
        }
        let current_role = role(&current)?;
        if matches!(
            current_role.as_str(),
            "AXWindow" | "AXSheet" | "AXApplication"
        ) {
            break;
        }
        if is_scroll_viewport_role(&current_role) {
            if let Some(viewport) = rect(&current) {
                if !point_in_viewport(point, viewport) {
                    return Some(ClippedByViewport {
                        role: current_role,
                        viewport,
                    });
                }
            }
        }
        next = parent(&current);
        visited.push(current);
    }
    None
}

unsafe fn element_clipping_viewport(
    element: AXUIElementRef,
    point: (f64, f64),
) -> Option<ClippedByViewport> {
    struct AxRef {
        ptr: AXUIElementRef,
        owned: bool,
    }
    impl Drop for AxRef {
        fn drop(&mut self) {
            if self.owned && !self.ptr.is_null() {
                unsafe { CFRelease(self.ptr as CFTypeRef) };
            }
        }
    }
    let start = AxRef {
        ptr: element,
        owned: false,
    };
    find_clipping_viewport(
        &start,
        point,
        |node| copy_element_attr(node.ptr, "AXParent").map(|ptr| AxRef { ptr, owned: true }),
        |node| copy_string_attr(node.ptr, "AXRole"),
        |node| crate::ax::bindings::element_screen_rect(node.ptr),
        |a, b| CFEqual(a.ptr as CFTypeRef, b.ptr as CFTypeRef) != 0,
    )
}

fn resolve_link_point_with(
    label: &str,
    window_id: u32,
    center: Option<(f64, f64)>,
    bounds: Option<crate::windows::WindowBounds>,
    clipping_viewport: impl FnOnce((f64, f64)) -> Option<ClippedByViewport>,
) -> Result<ResolvedPixelPoint, LinkPointRefusal> {
    let Some((screen_x, screen_y)) = center.filter(|(x, y)| x.is_finite() && y.is_finite()) else {
        return Err(LinkPointRefusal::MissingCenter {
            label: label.to_owned(),
        });
    };
    let Some(bounds) = bounds.filter(|bounds| {
        bounds.x.is_finite()
            && bounds.y.is_finite()
            && bounds.width.is_finite()
            && bounds.height.is_finite()
            && bounds.width > 0.0
            && bounds.height > 0.0
    }) else {
        return Err(LinkPointRefusal::WindowNotFound { window_id });
    };
    let Some((win_local_x, win_local_y)) = resolve_link_window_local((screen_x, screen_y), &bounds)
    else {
        return Err(LinkPointRefusal::OutsideWindow {
            label: label.to_owned(),
            window_id,
            local_x: screen_x - bounds.x,
            local_y: screen_y - bounds.y,
            width: bounds.width,
            height: bounds.height,
        });
    };
    if let Some(clipped) = clipping_viewport((screen_x, screen_y)) {
        return Err(LinkPointRefusal::ClippedByViewport {
            label: label.to_owned(),
            viewport_role: clipped.role,
            local_x: screen_x - clipped.viewport[0],
            local_y: screen_y - clipped.viewport[1],
            width: clipped.viewport[2],
            height: clipped.viewport[3],
        });
    }
    Ok(ResolvedPixelPoint {
        screen_x,
        screen_y,
        win_local_x,
        win_local_y,
    })
}

unsafe fn resolve_live_link_point(
    element: AXUIElementRef,
    label: &str,
    window_id: u32,
    center: Option<(f64, f64)>,
) -> Result<ResolvedPixelPoint, LinkPointRefusal> {
    let bounds = crate::windows::window_bounds_by_id(window_id);
    resolve_link_point_with(label, window_id, center, bounds, |point| {
        element_clipping_viewport(element, point)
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
const SELECTION_READBACK_SETTLE: std::time::Duration = std::time::Duration::from_millis(200);
const SELECTION_READBACK_STABILITY: std::time::Duration = std::time::Duration::from_millis(250);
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

/// Whether `shows_menu` reports a menu before `timeout` (#6082). Returns as
/// soon as it does; a press that opens nothing costs the full timeout.
/// `shows_menu` gets the deadline and must not read past it.
fn menu_appeared(
    mut shows_menu: impl FnMut(std::time::Instant) -> bool,
    timeout: std::time::Duration,
    poll: std::time::Duration,
) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if shows_menu(deadline) {
            return true;
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return false;
        }
        std::thread::sleep(poll.min(left));
    }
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
            if let Some(parent) = copy_element_attr(element, "AXParent") {
                if bound(parent) {
                    nodes.extend(copy_children(parent));
                }
                CFRelease(parent as CFTypeRef);
            }
        }
    }
    // The element is the snapshot's; give it the walker's bound back.
    let _ = AXUIElementSetMessagingTimeout(element, crate::ax::tree::AX_MESSAGING_TIMEOUT_SECONDS);
    let mut found = false;
    for node in nodes {
        if !found
            && bound(node)
            && copy_string_attr(node, "AXRole").as_deref() == Some("AXMenu")
            && bound(node)
        {
            let items = copy_children(node);
            found = !items.is_empty();
            for item in items {
                CFRelease(item as CFTypeRef);
            }
        }
        CFRelease(node as CFTypeRef);
    }
    found
}

/// Whether an element-token AXPress would be a silent no-op that a routed
/// pixel click should replace. AX returns success for a press the element
/// never advertised; on web content that press is hollow, because Chromium
/// advertises and performs AXPress only in screen-reader mode, which an
/// embedder such as Dia never enters. `in_web_content` is only evaluated for
/// an unadvertised press.
fn press_is_hollow(advertised: &[String], in_web_content: impl FnOnce() -> bool) -> bool {
    !advertised.iter().any(|action| action == "AXPress") && in_web_content()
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
    /// The pressed window disappeared from WindowServer.
    Closed,
    /// An attached modal sheet opened over the pressed element, which was
    /// proven clear of sheets immediately before the press.
    OpenedSheet,
}

/// Whether WindowServer's description of a pressed window says it closed.
///
/// Only a missing record is a close. A window that is merely hidden (an
/// ordered-out panel, a minimized window, one made fully transparent) still
/// has a record, off screen or at alpha 0, and can come back, so it counts as
/// open: reporting it closed would hide a dialog that is still there.
fn window_closed(description: Option<&crate::windows::WindowDescription>) -> bool {
    description.is_none()
}

/// Whether an erroring press closed its own window or opened an attached modal
/// sheet over the target. A window that was already gone when the press ran
/// (closed between the snapshot and the press) did not transition because of
/// the press, so a dead element's error is not polled or reported as landed.
fn press_window_outcome(
    open_before_press: bool,
    observe: impl FnOnce() -> Option<ErroringPressWindowOutcome>,
) -> Option<ErroringPressWindowOutcome> {
    if !open_before_press {
        return None;
    }
    observe()
}

/// Poll in a single bounded loop for either the pressed window closing or a
/// newly attached modal sheet blocking the target element.
fn press_window_outcome_within(
    mut window_exists: impl FnMut() -> bool,
    mut sheet_blocks_target: impl FnMut() -> bool,
    timeout: std::time::Duration,
    poll: std::time::Duration,
) -> Option<ErroringPressWindowOutcome> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if !window_exists() {
            return Some(ErroringPressWindowOutcome::Closed);
        }
        if sheet_blocks_target() {
            return Some(ErroringPressWindowOutcome::OpenedSheet);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(poll);
    }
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
/// from `before`; return the new title.
fn replaced_element_title(
    err: crate::ax::bindings::AXError,
    before: &str,
    mut element_gone: impl FnMut() -> bool,
    mut window_title: impl FnMut() -> Option<String>,
    timeout: std::time::Duration,
    poll: std::time::Duration,
) -> Option<String> {
    if err != crate::ax::bindings::kAXErrorAttributeUnsupported {
        return None;
    }
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if element_gone() {
            if let Some(now) = window_title().filter(|now| now != before) {
                return Some(now);
            }
        }
        std::thread::sleep(poll.min(deadline.saturating_duration_since(std::time::Instant::now())));
    }
    None
}

/// The element's window and its title, read right before an AXOpen.
/// `element` must be a valid (retained) `AXUIElementRef`.
pub(super) unsafe fn window_before_open(
    element: AXUIElementRef,
) -> Option<(crate::ax::snapshot::RetainedElement, String)> {
    let window = copy_element_attr(element, "AXWindow")?;
    let retained = crate::ax::snapshot::RetainedElement::retain(window as usize);
    // Short reads, here and in the poll after the action.
    let _ = crate::ax::bindings::AXUIElementSetMessagingTimeout(window, 0.1);
    let title = copy_string_attr(window, "AXTitle");
    CFRelease(window as CFTypeRef);
    Some((retained, title?))
}

/// After AXOpen on `element` returned `err`: the window's new title when the
/// open replaced its own element (see `replaced_element_title`).
pub(super) unsafe fn replaced_by_open(
    element: AXUIElementRef,
    err: crate::ax::bindings::AXError,
    window: &RetainedElement,
    before: &str,
) -> Option<String> {
    use crate::ax::bindings::AXUIElementSetMessagingTimeout;
    let window = window.as_ptr() as AXUIElementRef;
    // Short reads keep the poll near its 800 ms budget; the element then gets
    // the walker's bound back.
    let _ = AXUIElementSetMessagingTimeout(element, 0.1);
    let now = replaced_element_title(
        err,
        before,
        || crate::ax::bindings::element_destroyed(element),
        || copy_string_attr(window, "AXTitle"),
        std::time::Duration::from_millis(800),
        std::time::Duration::from_millis(50),
    );
    let _ = AXUIElementSetMessagingTimeout(element, crate::ax::tree::AX_MESSAGING_TIMEOUT_SECONDS);
    now
}

/// The value `read` returns when, before `timeout`, it satisfies `shows` and
/// a second read `stability` later agrees on it. Some apps (Finder's toolbar
/// view switcher) apply a press and still return an AX error.
fn settled_value(
    shows: impl Fn(&str) -> bool,
    mut read: impl FnMut() -> Option<String>,
    timeout: std::time::Duration,
    poll: std::time::Duration,
    stability: std::time::Duration,
) -> Option<String> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(now) = read().filter(|now| shows(now)) {
            std::thread::sleep(stability);
            if read().as_deref() == Some(now.as_str()) {
                return Some(now);
            }
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(poll);
    }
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

/// Return the prior foreground pid that should be restored after a raw
/// background pixel click.
///
/// This decision deliberately depends on observed application state rather
/// than the private focus recipe's return value. The recipe can be unavailable
/// or partially fail while the raw click still makes the target AppKit-active;
/// in that case the allow-target suppression lease will not restore it for us.
fn background_pixel_restore_pid(
    activation_policy: PixelActivationPolicy,
    prior_front: Option<i32>,
    target_pid: i32,
    observed_front: Option<i32>,
) -> Option<i32> {
    if activation_policy == PixelActivationPolicy::AllowTargetWithoutRaise
        && prior_front != Some(target_pid)
        && observed_front == Some(target_pid)
    {
        prior_front
    } else {
        None
    }
}

/// Hand the user's frontmost app and key window back after a raw background
/// pixel action that ran the focus-without-raise prologue (click, drag).
///
/// The no-raise record can make NSWorkspace report the target as active even
/// though its window never moved in z-order. Once the input has been queued,
/// restore the prior app if the target is still reported frontmost. Base this
/// on observed state, not `focus_without_raise`: the private recipe can report
/// failure after partially activating the target, and the raw input can
/// self-activate even when that recipe is unavailable. Do not overwrite a
/// different app here; the wildcard suppression lease handles genuine side
/// effects.
pub(super) async fn restore_user_focus_after_background_pixel(
    undo: crate::focus_arbiter::UndoWatch,
    pid: i32,
    prior_front: Option<i32>,
    prior_key_wid: Option<u32>,
    window_id: Option<u32>,
    focus_without_raise: bool,
) {
    if prior_front == Some(pid) {
        return;
    }
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let reactivated = if let Some(previous_pid) = background_pixel_restore_pid(
        PixelActivationPolicy::AllowTargetWithoutRaise,
        prior_front,
        pid,
        apps::frontmost_pid(),
    )
    .filter(|_| undo.decide() == crate::focus_arbiter::Decision::Undo)
    {
        let _ = apps::reactivate_app(previous_pid);
        wait_until_frontmost(previous_pid, std::time::Duration::from_millis(300)).await;
        true
    } else {
        false
    };
    // The prologue leaves the user's window key, but the input can still make
    // the target self-activate, and re-activating the prior app does not by
    // itself make its window key again. Post the focus record to the user's
    // window only then, or when WindowServer's key focus left the user's app.
    // Posting it while their window is still key re-activates their app
    // (AppKit sends it didBecomeActive), which Bench v2 counted as a
    // disturbance after every background pixel click.
    if let (Some(previous_pid), Some(wid)) = (prior_front, window_id) {
        let key_moved = user_focus_needs_restore(
            reactivated,
            focus_without_raise,
            crate::input::skylight::key_focus_pid(),
            previous_pid,
        );
        if key_moved && apps::frontmost_pid() == Some(previous_pid) {
            let _ = spawn_blocking(move || {
                crate::input::skylight::restore_focus_after_without_raise(
                    previous_pid,
                    prior_key_wid,
                    pid,
                    wid,
                )
            })
            .await;
        }
    }
}

/// Whether the user's window needs the focus record back after a background
/// pixel action: their app was re-activated, or WindowServer's key focus
/// (`key_focus`) left it. Not when it never moved, since the record then makes
/// their app become active again.
fn user_focus_needs_restore(
    reactivated: bool,
    focus_without_raise: bool,
    key_focus: Option<i32>,
    previous_pid: i32,
) -> bool {
    reactivated || (focus_without_raise && key_focus.is_some_and(|pid| pid != previous_pid))
}

/// Poll until `pid` is the frontmost application or `budget` runs out.
async fn wait_until_frontmost(pid: i32, budget: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + budget;
    loop {
        if apps::frontmost_pid() == Some(pid) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
}

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "click".into(),
        description: "Use element_token from the latest AX tree for this window. For custom surfaces use visible \
            window screenshot x/y. Right-click on a token uses \
            AXShowMenu. A double-click uses AXOpen where advertised, otherwise the element centre. Middle-click uses its centre. Use show_alternate_ui for supported hover \
            controls.\n\
            \n\
            A popup press waits up to 1 s for items and leaves the menu open. Prefer set_value for a \
            known choice. Background presses that would raise a web select or covered popup are \
            refused (select_menu_would_raise_window or background_unavailable with \
            popup_menu_would_raise_window). A menu button can raise its window. It waits for 3 s of \
            keyboard and button inactivity and 0.5 s of pointer inactivity. After 8 s, user_busy means \
            nothing was sent.".into(),
        input_schema: serde_json::json!({
            "type": "object",
            // `pid` is conditionally required — needed for window/element clicks
            // but omitted for windowless `scope:"desktop"` clicks — so it is NOT
            // in `required`; the code validates it with a clear error when needed.
            // (Keeps the contract consistent across platforms; see
            // cua_driver_core::tool_schema.)
            "required": [],
            "properties": {
                "session": cua_driver_core::tool_schema::session_schema(),
                "pid":           { "type": "integer", "description": "Target process ID. Optional with element_token (it carries the pid)." },
                "window_id":     { "type": "integer", "description": "Target window ID. Omit with element_token." },
                "element_token": cua_driver_core::tool_schema::element_token_schema(),
                "capture_id": { "type": "string", "description": "Optional capture ID from get_window_state or get_desktop_state. With x,y it is consumed atomically; stale or mismatched captures are refused." },
                "x":             { "type": "number",  "description": "X in screenshot pixels (get_window_state PNG, or get_desktop_state PNG for a desktop target)." },
                "y":             { "type": "number",  "description": "Y in screenshot pixels from the image selected by target." },
                "action":        { "type": "string",  "description": "AX action: press (default), show_menu, pick, confirm, cancel, open, show_alternate_ui, show_default_ui; or an element's published custom_actions name or raw envelope. show_alternate_ui reveals hover-only controls on an element that lists it, without the pointer." },
                "button": cua_driver_core::tool_schema::click_button_schema(),
                "count":         { "type": "integer", "description": "Left clicks (1–3). Default 1." },
                "modifier": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Modifier keys: cmd, shift, option/alt, ctrl."
                },
                "debug_image_out": {
                    "type": "string",
                    "description": "Write a screenshot with a crosshair at (x, y) to this path. Needs window_id."
                },
                "delivery_mode": {
                    "type": "string",
                    "enum": ["background", "foreground"],
                    "description": "Default \"background\" (no fronting). \"foreground\" briefly fronts the window, acts, then restores the prior app; needs window_id and is required for modified clicks. Escalate in order: AX element_token, background pixel, foreground, checking state between rungs; a click has no read-back except list-row selection."
                },
                "scope": {
                    "type": "string",
                    "enum": ["window", "desktop"],
                    "description": "Default \"window\". \"desktop\": x,y with no pid/window_id are get_desktop_state screenshot pixels."
                }
            },
            "additionalProperties": false
        }),
        read_only:   false,
        destructive: true,
        idempotent:  false,
        open_world:  true,
    })
}

#[async_trait]
impl Tool for ClickTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        if args["button"] == "none" {
            return self.hover(args).await;
        }
        // Fast path (CUA-3102): the guards below leave their check summary
        // here; it lands in the result under `fast_path`. Off by default.
        let mut fast_path = None;
        let mut result = self.invoke_guarded(args, &mut fast_path).await;
        crate::fast_path_guard::annotate(&mut result, fast_path);
        result
    }
}

impl ClickTool {
    async fn invoke_guarded(&self, args: Value, fast_path: &mut Option<Value>) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;

        // ── Window-less screen-absolute branch (scope="desktop") ──────
        // x,y given with NO pid and NO window_id → the coordinates are TRUE
        // SCREEN pixels. This is the foreground, vision-driven desktop-scope
        // path. Require an explicit desktop target for screen coordinates.
        let has_pid = args.get("pid").map(|v| !v.is_null()).unwrap_or(false);
        let has_window_id = args.get("window_id").map(|v| !v.is_null()).unwrap_or(false);
        let has_xy = args.get("x").map(|v| v.is_number()).unwrap_or(false)
            && args.get("y").map(|v| v.is_number()).unwrap_or(false);
        let capture_id = args.opt_str("capture_id");
        if capture_id.is_some() && !has_xy {
            return ToolResult::error("click.capture_id requires pixel coordinates x and y.")
                .with_structured(serde_json::json!({ "code": "invalid_arguments" }));
        }
        if has_xy && !has_pid && !has_window_id {
            let scope = args.str_or("scope", "window");
            if scope != "desktop" {
                return ToolResult::error(
                    "click requires a window target for window pixels. For screen pixels from \
                     get_desktop_state, pass a desktop target with display_id=\"primary\".",
                )
                .with_structured(serde_json::json!({
                    "code": "desktop_scope_disabled",
                    "scope": scope,
                    "suggestion": "pass target={\"kind\":\"desktop\",\"display_id\":\"primary\"}",
                }));
            }
            let input = match parse_legacy_click_input(&args) {
                Ok(input) => input,
                Err(result) => return result,
            };
            let sx_shot = input.x;
            let sy_shot = input.y;
            // ── Desktop-screenshot pixels → logical screen points ──────────────
            // The vision invariant: the pixel an agent reads off the screenshot it
            // was handed is the pixel that gets clicked. `get_desktop_state`
            // captures the display at native pixels (e.g. 3024×1964 on a 2×
            // Retina display whose logical size is 1512×982) and may downsize
            // it to `max_image_dimension` (default 1366 px); without
            // `capture_id`, `desktop_capture_scale` scales capped coordinates
            // back to native pixels at dispatch. Everything below — the
            // window-under-point hit test (logical CGWindow bounds), the cursor
            // warp, and the CGEvent post — operates in LOGICAL screen points,
            // so native pixels must be divided by the backing scale.
            let (sx, sy) = if let Some(ref capture_id) = capture_id {
                match self
                    .state
                    .capture_bindings
                    .admit_desktop_click(capture_id, &args, sx_shot, sy_shot)
                {
                    Ok(point) => point,
                    Err(refusal) => return refusal,
                }
            } else {
                super::desktop_screenshot_point(sx_shot, sy_shot)
            };
            let button = input
                .button
                .unwrap_or(ClickButton::Left)
                .as_str()
                .to_owned();
            let count = input.count.unwrap_or(1) as usize;
            if count == 0 {
                return ToolResult::error("click.count must be at least 1.")
                    .with_structured(serde_json::json!({ "code": "invalid_arguments" }));
            }
            if let Some(refusal) =
                super::desktop_pointer_guard::check("click", &args, vec![(sx, sy)]).await
            {
                return refusal;
            }
            // Glide the session's agent cursor to the screen point for visibility.
            let cursor_key = super::cursor_tools::resolve_cursor_key(&args);
            crate::cursor::overlay::animate_cursor_to(cursor_key.clone(), sx, sy).await;
            self.state
                .cursor_registry
                .update_position(&cursor_key, sx, sy);
            // Press edge for the agent-cursor overlay (renders a click pulse on
            // viewers via the cursor hook).
            self.state.cursor_registry.note_press(&cursor_key, sx, sy);

            let btn = button.clone();
            let desktop_modifiers: Vec<String> = args.str_array("modifier");
            let prompt = PromptInput::from_args(&args);
            let result = spawn_blocking(move || -> anyhow::Result<()> {
                // Desktop scope is explicitly foreground and vision-driven: post
                // at the global HID tap so WindowServer delivers to the window
                // actually visible at this point. PID-posting here would silently
                // turn the foreground contract back into background delivery.
                let modifier_refs: Vec<&str> =
                    desktop_modifiers.iter().map(String::as_str).collect();
                crate::input::mouse::click_at_xy_desktop_with_modifiers(
                    prompt,
                    sx,
                    sy,
                    count,
                    &btn,
                    &modifier_refs,
                )
            })
            .await;
            let button_label = match button.as_str() {
                "right" => "right-click",
                "middle" => "middle-click",
                _ => "click",
            };
            return match result {
                Ok(Ok(())) => ToolResult::text(format!(
                    "✅ Sent screen-absolute {button_label} at desktop-pixel \
                     ({sx_shot:.0},{sy_shot:.0}) → screen-point ({sx:.0},{sy:.0}) \
                     (desktop scope; not driver-verified)."
                ))
                .with_structured(serde_json::json!({ "path": "cgevent_hid", "verified": false, "effect": "unverifiable" })),
                Ok(Err(e)) => crate::security_prompt::tool_result(&e).unwrap_or_else(|| {
                    ToolResult::error(format!("desktop-scope click failed: {e}"))
                }),
                Err(e) => ToolResult::error(format!("task error: {e}")),
            };
        }

        let pid = match super::target_pid(&self.state, &args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        // Resolve this action's cursor key so its click-pulse / glide land on
        // the calling session's cursor, not the shared "default" one.
        let cursor_key = super::cursor_tools::resolve_cursor_key(&args);

        let window_id_arg = args.opt_u64("window_id");
        let resolved = match self.state.snapshots.resolve(pid, &args) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let (element_index, window_id, element_guard) = resolved.into_parts(window_id_arg);
        if capture_id.is_some() && element_guard.is_some() {
            return ToolResult::error(
                "click.capture_id is valid only for the pixel x,y path, not element actions.",
            )
            .with_structured(serde_json::json!({ "code": "invalid_arguments" }));
        }
        let window_id = match super::native_window_id(window_id) {
            Ok(window_id) => window_id,
            Err(error) => return error,
        };
        let x = args
            .opt_f64("x")
            .or_else(|| args.opt_i64("x").map(|i| i as f64));
        let y = args
            .opt_f64("y")
            .or_else(|| args.opt_i64("y").map(|i| i as f64));
        let action = args.str_or("action", "press");
        if element_guard.is_none() {
            if let Err(error) = validate_click_action(&action, None) {
                return ToolResult::error(format!("click: {error}"));
            }
        }
        // Surface 5: optional `button` arg, default "left" preserves legacy behaviour.
        // Pixel path: routes to left/right/middle CGEvent primitives.
        // AX path: "right" delegates to AXShowMenu;
        // "middle" has no AX equivalent and falls back to a pixel middle-click
        // at the element's screen-space center.
        let button_str = args.str_or("button", "left").to_lowercase();
        // delivery_mode: per-call ladder rung. Foreground briefly activates the
        // target for both AX and pixel paths, then restores the prior app.
        let delivery_mode = super::DeliveryMode::parse(args.opt_str("delivery_mode").as_deref());
        // Reject unknown buttons explicitly so silent left-click fall-through can't
        // mask a typo. Keep "" → default left for old clients that never sent the field.
        if !matches!(button_str.as_str(), "" | "left" | "right" | "middle") {
            return ToolResult::error(format!(
                "click: unknown button \"{button_str}\" — expected one of left, right, middle."
            ));
        }
        let button_str = if button_str.is_empty() {
            "left".to_string()
        } else {
            button_str
        };
        let count = args.u64_or("count", 1) as usize;
        if !(1..=3).contains(&count) || count > 1 && (button_str != "left" || action != "press") {
            return ToolResult::error(
                "click.count must be 1–3. Multiple clicks require a left press.",
            );
        }

        let debug_image_out = args.opt_str("debug_image_out");
        let modifiers: Vec<String> = args.str_array("modifier");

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

        if let (Some(idx), Some(wid), Some(element_guard)) =
            (element_index, window_id, element_guard)
        {
            let foreground = delivery_mode.is_foreground();
            let lease = if foreground {
                None
            } else {
                Some(super::acquire_background_mutation(pid).await)
            };
            let prompt = PromptInput::from_args(&args);
            let click = ElementClick {
                pid,
                wid,
                idx,
                element: element_guard,
                foreground,
                action: resolve_element_click_action(&button_str, action),
                button: button_str,
                count,
                modifiers: modifiers.clone(),
                cursor_key: cursor_key.clone(),
                prompt,
            };
            let state = self.state.clone();
            // Keep the lease and retained element on the worker through
            // dispatch and handback, even if the async caller goes away. If the
            // target is an AXLink without AXPress, hand the lease right back so
            // ownership stays unbroken across the pixel-click handoff.
            match spawn_blocking(move || {
                let mut summary = None;
                let outcome = click.run(&state, &args, &mut summary);
                match outcome {
                    ElementClickOutcome::Done(result) => {
                        drop(lease);
                        (ElementClickOutcome::Done(result), summary, None)
                    }
                    ElementClickOutcome::ClickAtCenter(pixel) => {
                        (ElementClickOutcome::ClickAtCenter(pixel), summary, lease)
                    }
                }
            })
            .await
            {
                Ok((ElementClickOutcome::Done(result), summary, _)) => {
                    *fast_path = summary;
                    result
                }
                Ok((ElementClickOutcome::ClickAtCenter(pixel), summary, lease)) => {
                    *fast_path = summary;
                    self.dispatch_pixel_click(
                        PixelClickRequest {
                            pid,
                            window_id: Some(pixel.window_id),
                            screen_x: pixel.screen_x,
                            screen_y: pixel.screen_y,
                            win_local_x: pixel.win_local_x,
                            win_local_y: pixel.win_local_y,
                            action: "press".into(),
                            button: "left".into(),
                            count,
                            modifiers,
                            delivery_mode,
                            cursor_key,
                            prompt,
                            element: Some(pixel.origin),
                        },
                        lease,
                        fast_path,
                    )
                    .await
                }
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            }
        } else if let (Some(mut cx), Some(mut cy)) = (x, y) {
            // ── Pixel path ─────────────────────────────────────────────────

            if capture_id.is_some() && debug_image_out.is_some() {
                return ToolResult::error(
                    "click.capture_id is incompatible with debug_image_out; \
                     pass coordinates from the exact source capture directly.",
                )
                .with_structured(serde_json::json!({ "code": "invalid_arguments" }));
            }

            // debug_image_out: capture fresh screenshot, overlay crosshair BEFORE
            // any coordinate translation (so it shows received coords in the same
            // space the caller was reasoning in).
            if let Some(ref dbg_path) = debug_image_out {
                match window_id {
                    None => return ToolResult::error("debug_image_out requires window_id."),
                    Some(wid) => {
                        // Session-effective max dimension so debug_image_out
                        // matches the resize the calling session sees in
                        // get_window_state (precedence: session override > global).
                        let max_dim = self.state.session_config.effective_max_image_dimension(
                            args.opt_str("_session_id").as_deref(),
                            &self.state.config.read().unwrap(),
                        );
                        let dbg_path_c = dbg_path.clone();
                        let dbg_result = spawn_blocking(move || {
                            let png = crate::capture::screenshot_window_bytes(wid)?;
                            let png = crate::capture::resize_png_if_needed(&png, max_dim)?;
                            crate::capture::write_crosshair_png(&png, cx, cy, &dbg_path_c)
                        })
                        .await;
                        match dbg_result {
                            Err(e) => {
                                return ToolResult::error(format!(
                                    "debug_image_out task failed: {e}. Not dispatching click."
                                ))
                            }
                            Ok(Err(e)) => {
                                return ToolResult::error(format!(
                                    "debug_image_out write failed: {e}. Not dispatching click."
                                ))
                            }
                            Ok(Ok(())) => {}
                        }
                    }
                }
            }

            if let Some(ref capture_id) = capture_id {
                let wid = match window_id {
                    Some(window_id) => window_id,
                    None => {
                        return ToolResult::error(
                            "window capture_id requires the matching pid and window_id.",
                        )
                        .with_structured(serde_json::json!({ "code": "invalid_arguments" }));
                    }
                };
                match self
                    .state
                    .capture_bindings
                    .admit_window_click(capture_id, &args, pid, wid, cx, cy)
                {
                    Ok((action_x, action_y)) => {
                        cx = action_x;
                        cy = action_y;
                    }
                    Err(refusal) => return refusal,
                }
            } else {
                let ratio = match super::screenshot_scale(&self.state, &args, pid, window_id) {
                    Ok(ratio) => ratio,
                    Err(refusal) => return refusal,
                };
                // Coordinates are in the downscaled image space; scale back to native pixels.
                cx *= ratio;
                cy *= ratio;
            }

            // ── Window-local → screen coordinate translation ──────────────────
            // `click_at_xy` accepts screen-space coordinates (top-left origin).
            // Callers supply window-local screenshot pixels; `px_frame` adds the
            // window's screen-origin (and divides out the Retina backing scale)
            // to produce the final screen position, or refuses when the window
            // has no live frame — see px_frame's module docs for why there is
            // no screen-absolute fallback.
            //
            // win_local_x/y: window-local logical-pixel coords used when the
            // Chromium recipe falls back to public PID posting. Its SkyLight
            // route uses the translated screen coordinates instead.
            let (screen_x, screen_y, win_local_x, win_local_y) = if let Some(wid) = window_id {
                match super::px_frame::resolve_or_refuse(wid).await {
                    Ok(frame) => {
                        let (sx, sy, lx, ly) = frame.to_screen(cx, cy);
                        // A window-local point outside the live frame would
                        // dispatch onto whatever occupies that screen point —
                        // the same wrong-surface misclick class as #2237.
                        // Refuse in background, where the caller cannot see
                        // what is actually under the translated point.
                        if !delivery_mode.is_foreground()
                            && (lx < 0.0
                                || ly < 0.0
                                || lx > frame.bounds.width
                                || ly > frame.bounds.height)
                        {
                            return ToolResult::error(format!(
                                "click: window-local point ({lx:.1}, {ly:.1}) pt lies outside \
                                 window {wid}'s {:.0}×{:.0} pt frame; background delivery \
                                 refused. Re-read coordinates from a fresh get_window_state \
                                 screenshot.",
                                frame.bounds.width, frame.bounds.height
                            ));
                        }
                        (sx, sy, lx, ly)
                    }
                    Err(refusal) => return refusal,
                }
            } else {
                // No window_id → treat x,y as screen coordinates (legacy behaviour).
                (cx, cy, cx, cy)
            };

            // ── Exact-target background gate (macOS background input v1) ──
            // A window-addressed background pixel action targets coordinates,
            // which only mean something while the exact window is current and
            // not minimized/hidden: a stale target would let the pid-scoped
            // hit-test or routed events land on a same-process sibling. Gate
            // BEFORE the AX hit-test backend and any cursor/dispatch work.
            // delivery_mode:"foreground" stays the explicit last resort.
            let mutation_lease_held = crate::background_mutation::held_by_current_task(pid);
            let mutation_lease = if !delivery_mode.is_foreground() && !mutation_lease_held {
                if let Some(wid) = window_id {
                    match super::gate_background_window_action(
                        pid,
                        wid,
                        None,
                        cua_driver_core::background_input::BackgroundAction::WindowPointer,
                    )
                    .await
                    {
                        Ok(lease) => Some(lease),
                        Err(refusal_result) => return refusal_result,
                    }
                } else {
                    None
                }
            } else {
                None
            };

            // Fast path: window guards, then the AX or pixel check at the
            // point, before the cursor moves (so hover cannot change the crop).
            let (screen_x, screen_y, win_local_x, win_local_y) = if let Some(wid) = window_id {
                match crate::fast_path_guard::guard_pixel(
                    self.state.guard_store.clone(),
                    args.opt_str("_session_id"),
                    "click",
                    pid,
                    wid,
                    (win_local_x, win_local_y),
                    (screen_x, screen_y),
                    delivery_mode.is_foreground(),
                )
                .await
                {
                    crate::fast_path_guard::Outcome::Refuse(refusal) => return refusal,
                    crate::fast_path_guard::Outcome::Proceed { summary, relocate } => {
                        *fast_path = summary;
                        match relocate {
                            Some((dx, dy)) => (
                                screen_x + dx,
                                screen_y + dy,
                                win_local_x + dx,
                                win_local_y + dy,
                            ),
                            None => (screen_x, screen_y, win_local_x, win_local_y),
                        }
                    }
                }
            } else {
                (screen_x, screen_y, win_local_x, win_local_y)
            };

            self.dispatch_pixel_click(
                PixelClickRequest {
                    pid,
                    window_id,
                    screen_x,
                    screen_y,
                    win_local_x,
                    win_local_y,
                    action,
                    button: button_str,
                    count,
                    modifiers,
                    delivery_mode,
                    cursor_key,
                    prompt: PromptInput::from_args(&args),
                    element: None,
                },
                mutation_lease,
                fast_path,
            )
            .await
        } else {
            ToolResult::error("Provide either element_token or (x + y). pid is required for x,y clicks; an element_token carries its own pid.")
        }
    }

    /// Execute a resolved window- or screen-point click after coordinate
    /// translation, exact-target gating, and pre-cursor fast-path guards.
    /// Shared by `x, y` pixel clicks and token clicks on `AXLink` nodes that
    /// advertise no `AXPress`, so both paths use the same background
    /// focus-without-raise prologue, popup/occlusion refusals, foreground HID
    /// escalation, focus restoration, and honest unverifiable result contract.
    async fn dispatch_pixel_click(
        &self,
        req: PixelClickRequest,
        mutation_lease: Option<super::BackgroundMutationLease>,
        fast_path: &mut Option<Value>,
    ) -> ToolResult {
        let _mutation_lease = mutation_lease;
        let PixelClickRequest {
            pid,
            window_id,
            screen_x,
            screen_y,
            win_local_x,
            win_local_y,
            action,
            button: button_str,
            count,
            modifiers,
            delivery_mode,
            cursor_key,
            prompt,
            element: origin,
        } = req;
        let (origin_element, origin_label) = match origin {
            Some(origin) => (Some(origin.element), Some(origin.label)),
            None => (None, None),
        };

        // Pin the overlay above the target window BEFORE animating so
        // the cursor is already sandwiched correctly while it glides in.
        // Both PX deliveries below (AX hit-test and routed events) share
        // this glide, so the cursor shows whichever one lands the click.
        if let Some(wid) = window_id {
            crate::cursor::overlay::send_command(
                cursor_key.clone(),
                cursor_overlay::OverlayCommand::PinAbove(wid as u64),
            );
        }
        // Animate the visual cursor to the click point and wait for it to
        // arrive — mirrors Swift's `AgentCursor.shared.animateAndWait(to:)`.
        // A background pixel click that opens a popup's menu or a context
        // menu raises its window (see the element path above).
        if let Some(select_wid) = window_id.filter(|_| !delivery_mode.is_foreground()) {
            let context = button_str == "right";
            let refusal = spawn_blocking(move || unsafe {
                let element = element_at_screen_position(pid, screen_x, screen_y)?;
                let refusal = crate::ax::exact_target::element_window_id(element)
                    .is_some_and(|window| window.is(select_wid))
                    .then(|| {
                        super::menu_raise::background_menu_refusal(
                            pid, select_wid, None, element, context,
                        )
                    })
                    .flatten();
                CFRelease(element as _);
                refusal
            })
            .await
            .ok()
            .flatten();
            if let Some(refusal) = refusal {
                return refusal;
            }
        }
        crate::cursor::overlay::animate_cursor_to(cursor_key.clone(), screen_x, screen_y).await;
        // Keep the registry in sync with the overlay (see AX path above).
        self.state
            .cursor_registry
            .update_position(&cursor_key, screen_x, screen_y);
        self.state
            .cursor_registry
            .note_press(&cursor_key, screen_x, screen_y);

        // A background PX action can still use an accessibility delivery
        // backend after resolving the requested screen point. This keeps
        // targeting (PX) orthogonal to delivery (AX) and avoids making an
        // AppKit window key merely to satisfy first-mouse rules. Web
        // content takes the routed pixel path instead (see
        // `hit_test_acts_on`).
        let mut hit_test_prior_front = None;
        if let Some(hit_test_wid) = window_id.filter(|_| {
            should_run_px_hit_test(
                origin_element.is_some(),
                delivery_mode.is_foreground(),
                &button_str,
                count,
                &modifiers,
            )
        }) {
            let focus_only = action == "focus";
            let target = spawn_blocking(move || {
                resolve_hit_test_target(pid, hit_test_wid, screen_x, screen_y, focus_only)
            })
            .await;
            match target {
                Ok(Some(target)) => {
                    // Match the element-token AX path: an AXPress or
                    // AXFocused write can cause a background app to
                    // self-activate or open a window. Arm suppression and
                    // window observation only after resolving an
                    // actionable target so hit-test misses fall through to
                    // the raw pixel path without double-suppression or an
                    // observation wait.
                    let prior_front = apps::frontmost_pid();
                    hit_test_prior_front = prior_front;
                    let snapshot = WindowChangeDetector::snapshot(prior_front);
                    let watch_page = watches_page_after_press();
                    let dispatched = focus_guard::with_focus_suppressed(
                        Some(pid),
                        prior_front,
                        "click.px_hit_test",
                        || async move {
                            spawn_blocking(move || {
                                dispatch_hit_test_target(pid, target, focus_only, watch_page)
                            })
                            .await
                        },
                    )
                    .await;
                    let changes = snapshot.detect_async().await;
                    match dispatched {
                        Ok(outcome) => {
                            if let Some(result) =
                                hit_test_press_result(&outcome, focus_only, &changes)
                            {
                                crate::cursor::overlay::send_command(
                                    cursor_key.clone(),
                                    cursor_overlay::OverlayCommand::ClickPulse {
                                        x: screen_x,
                                        y: screen_y,
                                    },
                                );
                                return result;
                            }
                            if focus_only {
                                return ToolResult::error(
                                    "Background PX focus is unavailable at the requested point."
                                        .to_owned(),
                                )
                                .with_structured(
                                    serde_json::json!({
                                        "code": "background_unavailable"
                                    }),
                                );
                            }
                        }
                        Err(error) if focus_only => {
                            return ToolResult::error(format!(
                                "Background PX focus failed: {error}"
                            ))
                            .with_structured(serde_json::json!({
                                "code": "background_unavailable"
                            }));
                        }
                        Err(_) => {}
                    }
                }
                Ok(None) if focus_only => {
                    return ToolResult::error(
                        "Background PX focus is unavailable at the requested point.".to_owned(),
                    )
                    .with_structured(serde_json::json!({
                        "code": "background_unavailable"
                    }));
                }
                Err(error) if focus_only => {
                    return ToolResult::error(format!("Background PX focus failed: {error}"))
                        .with_structured(serde_json::json!({
                            "code": "background_unavailable"
                        }));
                }
                Ok(None) | Err(_) => {}
            }
        }

        // Resolve the effective delivery posture before observation. A
        // requested foreground click without a window id still degrades to
        // background, matching the existing contract and result label.
        let fg = delivery_mode.is_foreground() && window_id.is_some();
        // The AX hit-test above presses a popup's own element when AX puts
        // it in this window (Chrome's omnibox rows). A routed event cannot.
        if let Some(wid) = window_id.filter(|_| !fg) {
            if let Err(refusal) =
                super::refuse_point_under_own_popup(pid, wid, screen_x, screen_y).await
            {
                return refusal;
            }
        }
        // Background delivery cannot satisfy a toolkit that reads the
        // hardware pointer; refuse before any activation or dispatch.
        let gesture = if button_str == "left" && modifiers.is_empty() {
            super::pixel_route::PointerGesture::LeftClick
        } else {
            super::pixel_route::PointerGesture::Other
        };
        let route =
            match super::pixel_route::resolve(pid, fg, window_id, "mouse_click", gesture).await {
                Ok(route) => route,
                Err(refusal) => return refusal,
            };
        let activation_policy =
            pixel_activation_policy(&button_str, fg, window_id.is_some(), route);

        // ── Focus-suppression wrap (Swift WindowChangeDetector + FocusGuard) ──
        // A pixel click can land on a "Sign In" button that opens a sheet
        // or a Safari link that activates a new tab — same side-effect
        // shape as the AX path, so we wrap identically.
        let prior_front = effective_prior_front(hit_test_prior_front, apps::frontmost_pid(), pid);
        let undo = crate::focus_arbiter::UndoWatch::arm();
        let snapshot = match activation_policy {
            PixelActivationPolicy::SuppressTarget => WindowChangeDetector::snapshot(prior_front),
            PixelActivationPolicy::AllowTargetWithoutRaise => {
                WindowChangeDetector::snapshot_allowing_activation(prior_front, pid)
            }
            PixelActivationPolicy::ForegroundAssist => {
                WindowChangeDetector::snapshot_without_suppression(prior_front)
            }
        };

        // A raw click can open a menu (a popup drawn without AX, a canvas
        // context menu); keep the user's key focus if it does.
        let _key_focus = if fg {
            None
        } else {
            spawn_blocking(move || crate::key_focus_guard::protect(pid))
                .await
                .ok()
                .flatten()
        };

        // The user's key window, read before the click, so the restore
        // below hands key status back to exactly that window.
        let prior_key_wid = match prior_front {
            Some(prior)
                if activation_policy == PixelActivationPolicy::AllowTargetWithoutRaise
                    && prior != pid =>
            {
                spawn_blocking(move || crate::input::skylight::key_window_of_pid(prior))
                    .await
                    .ok()
                    .flatten()
            }
            _ => None,
        };

        // Restore the Swift background-click prologue that was left
        // disconnected in the original Rust port. It makes an opaque
        // target AppKit-active without raising/restacking its window, which
        // is required by Chromium gates and remote-HID proxies such as
        // iPhone Mirroring. Re-pin after the focus record because changing
        // AppKit active state can disturb overlay ordering.
        let focus_without_raise =
            if activation_policy == PixelActivationPolicy::AllowTargetWithoutRaise {
                let wid = window_id.expect("activation policy requires window_id");
                match spawn_blocking(move || {
                    crate::input::mouse::prepare_background_pixel_click(pid, wid)
                })
                .await
                {
                    Ok(activated) => {
                        if !activated && crate::input::skylight::windowserver_connection_invalid() {
                            return super::windowserver_connection_refusal(pid, Some(wid));
                        }
                        crate::cursor::overlay::send_command(
                            cursor_key.clone(),
                            cursor_overlay::OverlayCommand::PinAbove(wid as u64),
                        );
                        activated
                    }
                    Err(error) => {
                        return ToolResult::error(format!(
                            "Background click activation task failed: {error}"
                        ));
                    }
                }
            } else {
                false
            };

        // Pulse only after the activation settle so it visually coincides
        // with the real target click rather than the private focus prelude.
        crate::cursor::overlay::send_command(
            cursor_key.clone(),
            cursor_overlay::OverlayCommand::ClickPulse {
                x: screen_x,
                y: screen_y,
            },
        );

        let mods_owned = modifiers.clone();
        // Surface 5: route to the right/middle CGEvent primitives when
        // button != left. Left-button path stays on the existing Chromium-
        // routed `click_at_xy_with_window_local` for back-compat.
        let button_kind = button_str.clone();
        let origin_label_for_prepare = origin_label.clone();
        let shadow_occlusion = std::sync::Arc::new(std::sync::Mutex::new(None));
        let shadow_occlusion_slot = std::sync::Arc::clone(&shadow_occlusion);
        let result = focus_guard::with_focus_suppressed(
                if activation_policy == PixelActivationPolicy::SuppressTarget {
                    Some(pid)
                } else {
                    None
                },
                prior_front,
                "click.pixel",
                || async move {
                    spawn_blocking(move || -> anyhow::Result<ResolvedPixelPoint> {
                        let initial_point = ResolvedPixelPoint {
                            screen_x,
                            screen_y,
                            win_local_x,
                            win_local_y,
                        };
                        let do_click = move |point: ResolvedPixelPoint| -> anyhow::Result<()> {
                            let ResolvedPixelPoint {
                                screen_x,
                                screen_y,
                                win_local_x,
                                win_local_y,
                            } = point;
                            let m: Vec<&str> = mods_owned.iter().map(String::as_str).collect();
                            if let (PixelClickRoute::BackgroundAppKitActivated, Some(wid)) =
                                (route, window_id)
                            {
                                let height = crate::windows::window_bounds_by_id(wid)
                                    .map(|bounds| bounds.height)
                                    .ok_or_else(|| {
                                        anyhow::anyhow!("window {wid} has no frame to click in")
                                    })?;
                                let _lease =
                                    crate::input::appkit_activation::ActivationLease::acquire(
                                        pid, wid,
                                    )
                                    .map_err(|reason| anyhow::anyhow!(reason))?;
                                return crate::input::appkit_activation::click(
                                    pid,
                                    wid,
                                    (screen_x, screen_y),
                                    (win_local_x, win_local_y),
                                    height,
                                    count,
                                );
                            }
                            if route == PixelClickRoute::ForegroundHid {
                                // The window is raised by now, so anything
                                // still over the point would take the click.
                                if let Some(wid) = window_id {
                                    if let Some(summary) = crate::fast_path_guard::ensure_uncovered(
                                        pid,
                                        wid,
                                        (screen_x, screen_y),
                                    )? {
                                        *shadow_occlusion_slot
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner()) = Some(summary);
                                    }
                                }
                                // Warp the hardware pointer to the mapped global
                                // point and post at the HID tap. The pointer stays
                                // at the target, as on Windows and X11, so apps that
                                // read the pointer when handling the event see it.
                                return crate::input::mouse::click_at_xy_desktop_with_modifiers(
                                    prompt,
                                    screen_x,
                                    screen_y,
                                    count,
                                    &button_kind,
                                    &m,
                                );
                            }
                            match button_kind.as_str() {
                                "right" => {
                                    if let Some(wid) = window_id {
                                        return crate::input::mouse::right_click_at_xy_with_window_local(
                                            pid, screen_x, screen_y, win_local_x, win_local_y, wid, &m, route == PixelClickRoute::BackgroundJavaAwt,
                                        );
                                    }
                                    crate::input::mouse::right_click_at_xy(pid, screen_x, screen_y, &m)
                                }
                                "middle" => {
                                    if let Some(wid) = window_id {
                                        return crate::input::mouse::middle_click_at_xy_with_window_local(
                                            pid, screen_x, screen_y, win_local_x, win_local_y, wid, &m,
                                        );
                                    }
                                    crate::input::mouse::middle_click_at_xy(pid, screen_x, screen_y, &m)
                                }
                                // "left" (default) or anything else — preserve legacy left-click path.
                                _ => {
                                    // When we know the window_id, use the targeted primitive so
                                    // foreground delivery can stamp window-local coordinates and
                                    // background delivery can retain the translated screen point
                                    // while adding Chromium routing fields (f40, f51, f58, f91, f92).
                                    if let Some(wid) = window_id {
                                        if route == PixelClickRoute::BackgroundJavaAwt {
                                            return crate::input::mouse::click_at_xy_native_mouse(
                                                pid, screen_x, screen_y, win_local_x, win_local_y, wid, count, &m,
                                            );
                                        }
                                        return crate::input::mouse::click_at_xy_with_window_local(
                                            pid, screen_x, screen_y,
                                            win_local_x, win_local_y,
                                            wid, count, &m,
                                            crate::input::mouse::WindowClickDelivery::from_foreground(fg),
                                        );
                                    }
                                    crate::input::mouse::click_at_xy(pid, screen_x, screen_y, count, &m)
                                }
                            }
                        };
                        let prepare_element =
                            |after_activation: bool| -> anyhow::Result<ResolvedPixelPoint> {
                                let Some(ref element) = origin_element else {
                                    return Ok(initial_point);
                                };
                                Dispatch::current().check()?;
                                ensure_observed_identity(element)?;
                                ensure_sheet_target(element)?;
                                if after_activation {
                                    crate::input::ax_actions::ensure_ax_action_enabled_after_activation(
                                        element.as_ptr(),
                                        "AXPress",
                                    )?;
                                } else {
                                    crate::input::ax_actions::ensure_ax_action_enabled(
                                        element.as_ptr(),
                                        "AXPress",
                                    )?;
                                }
                                let target_wid =
                                    window_id.ok_or(LinkPointRefusal::WindowNotFound {
                                        window_id: 0,
                                    })?;
                                let raw = element.as_ptr() as AXUIElementRef;
                                let live_center =
                                    unsafe { crate::ax::bindings::element_screen_center(raw) };
                                let label = origin_label_for_prepare.as_deref().unwrap_or("AXLink");
                                unsafe {
                                    resolve_live_link_point(raw, label, target_wid, live_center)
                                }
                                .map_err(Into::into)
                            };
                        // Foreground rung: front the exact window → HID click →
                        // restore the prior front process. The HID tap has no
                        // pid addressing, so activation must be proven (the
                        // window is AX-focused) or no input is sent.
                        let prepared_point = std::cell::Cell::new(initial_point);
                        match (route, window_id) {
                            (PixelClickRoute::ForegroundHid, Some(wid))
                                if origin_element.is_some() =>
                            {
                                crate::input::skylight::with_foreground_hid_activation_prepared(
                                    pid as libc::pid_t,
                                    wid,
                                    || {
                                        prepared_point.set(prepare_element(true)?);
                                        Ok(())
                                    },
                                    || do_click(prepared_point.get()),
                                )?;
                                Ok(prepared_point.get())
                            }
                            (PixelClickRoute::ForegroundHid, Some(wid)) => {
                                crate::input::skylight::with_foreground_hid_activation(
                                    pid as libc::pid_t,
                                    wid,
                                    || do_click(initial_point),
                                )?;
                                Ok(initial_point)
                            }
                            _ => {
                                let fresh = prepare_element(false)?;
                                do_click(fresh)?;
                                Ok(fresh)
                            }
                        }
                    })
                    .await
                },
            )
            .await;

        if activation_policy == PixelActivationPolicy::AllowTargetWithoutRaise {
            restore_user_focus_after_background_pixel(
                undo,
                pid,
                prior_front,
                prior_key_wid,
                window_id,
                focus_without_raise,
            )
            .await;
        }

        let changes = snapshot.detect_async().await;

        if let Some(summary) = shadow_occlusion
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            apply_shadow_occlusion(fast_path, summary);
        }

        let button_label = match (button_str.as_str(), count) {
            ("right", _) => "right-click",
            ("middle", _) => "middle-click",
            (_, 2) => "double-click",
            _ => "click",
        };
        match result {
            Ok(Ok(clicked)) => {
                if (clicked.screen_x, clicked.screen_y) != (screen_x, screen_y) {
                    self.state.cursor_registry.update_position(
                        &cursor_key,
                        clicked.screen_x,
                        clicked.screen_y,
                    );
                }
                let target = if route == PixelClickRoute::ForegroundHid {
                    format!(
                        "at screen-point ({:.0},{:.0}) for pid {pid}",
                        clicked.screen_x, clicked.screen_y
                    )
                } else {
                    format!("to pid {pid}")
                };
                let structured = serde_json::json!({
                    "path": super::pixel_route::path_label(route),
                    "verified": false,
                    "effect": "unverifiable",
                    "focus_without_raise": focus_without_raise
                });
                changes.result(
                    format_pixel_click_message(
                        button_label,
                        &target,
                        origin_label.as_deref(),
                        route,
                    ),
                    structured,
                )
            }
            Ok(Err(e)) => {
                if let Some(refusal) =
                    element_dispatch_refusal(pid, window_id.unwrap_or_default(), fg, &e)
                {
                    return refusal;
                }
                pixel_delivery_error_result(&e, route, button_label, window_id, fast_path)
            }
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
    }
}

struct PixelElementOrigin {
    element: RetainedElement,
    label: String,
}

struct PixelClickRequest {
    pid: i32,
    window_id: Option<u32>,
    screen_x: f64,
    screen_y: f64,
    win_local_x: f64,
    win_local_y: f64,
    action: String,
    button: String,
    count: usize,
    modifiers: Vec<String>,
    delivery_mode: super::DeliveryMode,
    cursor_key: String,
    prompt: PromptInput,
    element: Option<PixelElementOrigin>,
}

struct PixelClickTarget {
    window_id: u32,
    screen_x: f64,
    screen_y: f64,
    win_local_x: f64,
    win_local_y: f64,
    origin: PixelElementOrigin,
}

enum ElementClickOutcome {
    Done(ToolResult),
    ClickAtCenter(PixelClickTarget),
}

/// Record a shadow-mode post-activation occlusion verdict without discarding an
/// earlier pre-activation `would_refuse` verdict.
fn apply_shadow_occlusion(fast_path: &mut Option<Value>, summary: Value) {
    let already_would_refuse = fast_path
        .as_ref()
        .is_some_and(|existing| existing.get("would_refuse").is_some());
    if !already_would_refuse {
        *fast_path = Some(summary);
    }
}

/// Translate a pixel-delivery failure into its tool result, preserving the
/// occlusion refusal's own `fast_path` payload so `ClickTool::invoke` does not
/// overwrite it with the stale pre-activation `guard_pixel` summary.
fn pixel_delivery_error_result(
    error: &anyhow::Error,
    route: PixelClickRoute,
    button_label: &str,
    window_id: Option<u32>,
    fast_path: &mut Option<Value>,
) -> ToolResult {
    if let Some(refusal) = crate::security_prompt::tool_result(error) {
        return refusal;
    }
    if let Some(refusal) = crate::fast_path_guard::occluded_result("click", error) {
        *fast_path = None;
        return refusal;
    }
    if route == PixelClickRoute::ForegroundHid {
        return super::pixel_route::foreground_unavailable(
            button_label,
            window_id.unwrap_or_default(),
            &error.to_string(),
        );
    }
    ToolResult::error(format!("{button_label} failed: {error}"))
}

// ── AX click implementation (blocking) ───────────────────────────────────────

/// Actionable AX target resolved by the read-only background PX hit-test probe.
enum HitTestTarget {
    /// An item of an open web popup pressed via AX instead of a routed pixel
    /// click (#7696).
    WebPopupItem {
        item: crate::ax::snapshot::RetainedElement,
        role: String,
    },
    /// A native element that accepts `AXPress` (or `AXFocused` when
    /// `focus_only` is set).
    Element(crate::ax::snapshot::RetainedElement),
}

/// Resolve the actionable AX element under `(screen_x, screen_y)` in
/// `hit_test_wid` without performing any AX mutation.
fn resolve_hit_test_target(
    pid: i32,
    hit_test_wid: u32,
    screen_x: f64,
    screen_y: f64,
    focus_only: bool,
) -> Option<HitTestTarget> {
    // SAFETY: `element_at_screen_position` returns a newly retained element
    // reference; retaining it into `RetainedElement` and releasing the raw
    // handle ensures every exit path releases the AX object once.
    unsafe {
        let raw = element_at_screen_position(pid, screen_x, screen_y)?;
        let retained = crate::ax::snapshot::RetainedElement::retain(raw as usize);
        CFRelease(raw as _);
        let element = retained.as_ptr() as AXUIElementRef;
        // The pid-scoped hit-test can resolve an element from a
        // same-process sibling overlapping the requested point.
        // Require proven ancestry in the requested window before
        // acting; otherwise fall through to the routed pixel path
        // (already gated for this exact window).
        if !crate::ax::exact_target::element_window_id(element)
            .is_some_and(|window| window.is(hit_test_wid))
        {
            return None;
        }
        // An item of an open web popup takes an AXPress: the
        // routed click would close the popup first (#7696).
        let web_path = (!focus_only)
            .then(|| crate::ax::web_popup::WebPath::read(element))
            .flatten();
        if let Some((item, role)) = web_path.as_ref().and_then(|path| path.popup_item()) {
            return Some(HitTestTarget::WebPopupItem {
                item: item.clone(),
                role: role.to_owned(),
            });
        }
        if !hit_test_acts_on(
            focus_only,
            || {
                web_path.is_some()
                    || copy_string_attr(element, "AXRole").as_deref() == Some("AXWebArea")
                    || ancestor_roles(element)
                        .iter()
                        .any(|role| role == "AXWebArea")
            },
            || crate::ax::bindings::copy_action_names(element),
        ) {
            return None;
        }
        Some(HitTestTarget::Element(retained))
    }
}

/// Dispatch the AX mutation for a resolved background PX hit-test target.
fn dispatch_hit_test_target(
    pid: i32,
    target: HitTestTarget,
    focus_only: bool,
    watch_page: bool,
) -> HitTestPress {
    // SAFETY: Each `RetainedElement` holds a +1 reference on a live AX
    // element for the duration of this match arm.
    unsafe {
        match target {
            HitTestTarget::WebPopupItem { item, role } => {
                let item_ref = item.as_ptr() as AXUIElementRef;
                let page = watch_page
                    .then(|| ensure_sheet_target(&item).ok().flatten())
                    .flatten()
                    .and_then(|window| {
                        crate::ax::web_effect::PageProbe::before_press(pid, &role, window)
                    });
                let press = core_foundation::string::CFString::new("AXPress");
                let pressed_at = std::time::Instant::now();
                if AXUIElementPerformAction(item_ref, press.as_concrete_TypeRef())
                    != kAXErrorSuccess
                {
                    return HitTestPress::Missed;
                }
                let unchanged = page.is_some_and(|page| {
                    page.settle(pressed_at) == crate::ax::web_effect::PageChange::Unchanged
                });
                HitTestPress::WebPopupItem { role, unchanged }
            }
            HitTestTarget::Element(element) => {
                let element_ref = element.as_ptr() as AXUIElementRef;
                let delivered = if focus_only {
                    crate::input::ax_actions::focus_element(element_ref as usize).is_ok()
                } else {
                    let press = core_foundation::string::CFString::new("AXPress");
                    AXUIElementPerformAction(element_ref, press.as_concrete_TypeRef())
                        == kAXErrorSuccess
                };
                if delivered {
                    HitTestPress::Acted
                } else {
                    HitTestPress::Missed
                }
            }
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
) -> Option<ToolResult> {
    let (mut text, suspicion) = match outcome {
        HitTestPress::Missed => return None,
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
    Some(
        ToolResult::text(text)
            .with_structured(ax_click_structured("ax", false, suspicion, changes)),
    )
}

/// What the background PX hit-test did with the element under the point.
enum HitTestPress {
    /// Nothing: the routed pixel click takes over.
    Missed,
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

fn element_pointer_gesture(button: &str, count: usize, actions: &[String]) -> Option<&'static str> {
    match (button, count) {
        ("middle", _) => Some("middle-click"),
        ("left", 2) if !actions.iter().any(|action| action == "AXOpen") => Some("double-click"),
        ("left", 3) => Some("triple-click"),
        _ => None,
    }
}

impl ElementClick {
    fn run(
        mut self,
        state: &ToolState,
        args: &Value,
        fast_path: &mut Option<Value>,
    ) -> ElementClickOutcome {
        let (pid, wid, idx) = (self.pid, self.wid, self.idx);
        let ptr = self.element.as_ptr();
        let element = ptr as AXUIElementRef;
        let Some(target) = self.element.click_target() else {
            return ElementClickOutcome::Done(identity_refusal());
        };
        // Pick one actuator from the same retained target used by the guard.
        // A failed AXOpen never retries through a differently gated pointer.
        let pointer = element_pointer_gesture(&self.button, self.count, &target.actions);
        if self.count == 2 && pointer.is_none() {
            self.action = "open".into();
        }
        if !self.foreground {
            let action = if pointer.is_some() {
                BackgroundAction::WindowPointer
            } else {
                BackgroundAction::AxSemantic
            };
            if let Err(refusal) =
                super::decide_background_window_action_blocking(pid, wid, Some(ptr), action, false)
            {
                return ElementClickOutcome::Done(refusal);
            }
        }
        let center = target
            .frame
            .and_then(crate::ax::bindings::finite_screen_center);
        if let Err(error) = validate_click_action(&self.action, Some(&target.actions)) {
            return ElementClickOutcome::Done(ToolResult::error(format!("click: {error}")));
        }
        let route_link_to_pixel = should_route_link_click_to_pixel(
            &self.action,
            &self.button,
            &target.identity.role,
            &target.actions,
            target.actions_confirmed,
        );
        match crate::fast_path_guard::guard_element(
            &state.guard_store,
            pid,
            wid,
            args,
            ptr,
            &target,
            pointer.is_some() || route_link_to_pixel,
        ) {
            crate::fast_path_guard::Outcome::Refuse(refusal) => {
                return ElementClickOutcome::Done(refusal);
            }
            crate::fast_path_guard::Outcome::Proceed { summary, .. } => *fast_path = summary,
        }
        // Foreground activation is itself a side effect, and pixel-routed link
        // clicks bypass `perform_ax_click`'s write-time sheet check. Other
        // routes check for a sheet at the first actual write.
        let in_web_content = if self.foreground || route_link_to_pixel {
            match ensure_sheet_target(&self.element) {
                Ok(web_window) => web_window.is_some(),
                Err(_) => return ElementClickOutcome::Done(sheet_refusal()),
            }
        } else {
            false
        };
        if !self.foreground && matches!(self.action.as_str(), "press" | "show_menu") {
            if let Some(refusal) = super::menu_raise::background_menu_refusal_for_role(
                pid,
                wid,
                Some(idx),
                element,
                &target.identity.role,
                self.action == "show_menu",
            ) {
                return ElementClickOutcome::Done(refusal);
            }
        }
        if route_link_to_pixel {
            let origin_label = format_element_origin_label(
                idx,
                &target.identity.role,
                target.identity.title.as_deref(),
                target.identity.description.as_deref(),
            );
            let Some((screen_x, screen_y)) = center else {
                return ElementClickOutcome::Done(
                    LinkPointRefusal::MissingCenter {
                        label: origin_label,
                    }
                    .to_tool_result(),
                );
            };
            let target_wid = pixel_target_window_id(wid, unsafe {
                crate::ax::exact_target::element_window_id(element)
            });
            if !self.foreground {
                if let Err(refusal) = super::decide_background_window_action_blocking(
                    pid,
                    target_wid,
                    Some(ptr),
                    BackgroundAction::WindowPointer,
                    false,
                ) {
                    return ElementClickOutcome::Done(refusal);
                }
            }
            if (!self.foreground || apps::frontmost_pid() == Some(pid))
                && (crate::ax::actions::has_any(&target.actions) || in_web_content)
            {
                if let Err(error) =
                    crate::input::ax_actions::ensure_ax_action_enabled(ptr, "AXPress")
                {
                    return ElementClickOutcome::Done(self.error(error, "AX action"));
                }
            }
            if let Err(error) = Dispatch::current().check() {
                return ElementClickOutcome::Done(self.error(error, "AX action"));
            }
            let resolved = match unsafe {
                resolve_live_link_point(
                    element,
                    &origin_label,
                    target_wid,
                    Some((screen_x, screen_y)),
                )
            } {
                Ok(resolved) => resolved,
                Err(refusal) => return ElementClickOutcome::Done(refusal.to_tool_result()),
            };
            return ElementClickOutcome::ClickAtCenter(PixelClickTarget {
                window_id: target_wid,
                screen_x: resolved.screen_x,
                screen_y: resolved.screen_y,
                win_local_x: resolved.win_local_x,
                win_local_y: resolved.win_local_y,
                origin: PixelElementOrigin {
                    element: self.element.clone(),
                    label: origin_label,
                },
            });
        }
        if pointer.is_some() && self.foreground && apps::frontmost_pid() == Some(pid) {
            if let Err(error) = crate::input::ax_actions::ensure_ax_action_enabled(ptr, "click") {
                if let Some(refusal) = element_dispatch_refusal(pid, wid, self.foreground, &error) {
                    return ElementClickOutcome::Done(refusal);
                }
            }
        }

        if let Some((cx, cy)) = center {
            let key = &self.cursor_key;
            crate::cursor::overlay::send_command(
                key.clone(),
                cursor_overlay::OverlayCommand::PinAbove(wid.into()),
            );
            crate::cursor::overlay::animate_cursor_to_target(key.clone(), cx, cy, target.frame);
            state.cursor_registry.update_position(key, cx, cy);
            state.cursor_registry.note_press(key, cx, cy);
        }
        if let Some(gesture) = pointer {
            let Some((x, y)) = center else {
                return ElementClickOutcome::Done(ToolResult::error(
                    "Cannot resolve the element centre for a pointer click. Pass x and y directly.",
                ));
            };
            return ElementClickOutcome::Done(match self.pointer_click(x, y) {
                Ok(delivery) => element_pointer_result(pid, idx, gesture, delivery),
                Err(e) => self.error(e, gesture),
            });
        }

        let prior = apps::frontmost_pid();
        let snapshot = if self.foreground {
            WindowChangeDetector::snapshot_without_suppression(prior)
        } else {
            WindowChangeDetector::snapshot(prior)
        };
        let guard = (!self.foreground)
            .then(|| focus_guard::FocusGuard::protect(pid, prior, "click.AXPress"));
        let result = self.dispatch(target, prior).map(|(outcome, fronted)| {
            let suspicion = outcome.noop_suspicion();
            (outcome, suspicion, fronted)
        });
        if let Some(guard) = guard {
            guard.finish();
        }
        let acted_at = std::time::Instant::now();
        let changes = snapshot.detect();
        let result = match result {
            Ok((
                AxClickOutcome {
                    summary: mut msg,
                    needs_webkit_delay,
                    selection_verified,
                    selection_via_pixel,
                    ..
                },
                suspicion,
                fronted,
            )) => {
                // For text inputs in web content, wait for the page to move
                // DOM focus onto the field. The wait ends as soon as AX
                // reports the field focused and stable, and is capped by
                // `CUA_DRIVER_WEBKIT_SETTLE_MS` (default 800, the old fixed
                // wait). The window watch above already used part of it.
                if needs_webkit_delay {
                    let total = cua_driver_core::pacing::webkit_settle_cap();
                    if !total.is_zero() {
                        wait_for_web_focus(&self.element, total.saturating_sub(acted_at.elapsed()));
                    }
                }
                if suspicion == Some(NoopSuspicion::BackgroundWebUnchanged)
                    && changes.new_windows.is_empty()
                {
                    msg.push_str(BACKGROUND_WEB_NOOP_NOTE);
                }
                msg.push_str(&changes.result_suffix());
                let path = if selection_via_pixel {
                    if fronted {
                        "cgevent_fg"
                    } else {
                        "cgevent"
                    }
                } else if fronted {
                    "ax_fg"
                } else {
                    "ax"
                };
                let structured = ax_click_structured(path, selection_verified, suspicion, &changes);
                ToolResult::text(msg).with_structured(structured)
            }

            Err(e) => self.error(e, "AX action"),
        };
        ElementClickOutcome::Done(result)
    }

    fn error(&self, error: anyhow::Error, action: &str) -> ToolResult {
        element_dispatch_refusal(self.pid, self.wid, self.foreground, &error)
            .or_else(|| crate::security_prompt::tool_result(&error))
            .unwrap_or_else(|| ToolResult::error(format!("{action} failed: {error}")))
    }

    fn pointer_click(&self, cx: f64, cy: f64) -> anyhow::Result<ElementPointerDelivery> {
        let (pid, wid, foreground, prompt) = (self.pid, self.wid, self.foreground, self.prompt);
        Dispatch::current().check()?;
        let m: Vec<&str> = self.modifiers.iter().map(String::as_str).collect();
        // AppKit hit-tests the window-local stamp, so an unrouted
        // post never reaches the control (CUA-3797). Same as the
        // pixel path.
        let routed_click = || {
            let (wx, wy) = crate::windows::window_bounds_by_id(wid)
                .map(|b| (cx - b.x, cy - b.y))
                .ok_or_else(|| anyhow::anyhow!("cannot resolve bounds for window_id {wid}"))?;
            if self.button == "middle" {
                crate::input::mouse::middle_click_at_xy_with_window_local(
                    pid, cx, cy, wx, wy, wid, &m,
                )
            } else {
                crate::input::mouse::click_at_xy_with_window_local(
                    pid,
                    cx,
                    cy,
                    wx,
                    wy,
                    wid,
                    self.count,
                    &m,
                    crate::input::mouse::WindowClickDelivery::from_foreground(foreground),
                )
            }
        };
        // Re-read after any activation: the early read skips a
        // foreground call into a background app.
        let prepare = || {
            Dispatch::current().check()?;
            if foreground {
                ensure_observed_identity(&self.element)?;
            }
            ensure_sheet_target(&self.element)?;
            if foreground {
                crate::input::ax_actions::ensure_ax_action_enabled_after_activation(
                    self.element.as_ptr(),
                    "click",
                )
            } else {
                crate::input::ax_actions::ensure_ax_action_enabled(self.element.as_ptr(), "click")
            }
        };
        if foreground && !m.is_empty() {
            crate::input::skylight::with_foreground_hid_activation_prepared(
                pid as libc::pid_t,
                wid,
                prepare,
                || {
                    crate::input::mouse::click_at_xy_desktop_with_modifiers_preserving_cursor(
                        prompt,
                        cx,
                        cy,
                        self.count,
                        &self.button,
                        &m,
                    )
                },
            )
            .map(|()| ElementPointerDelivery::ForegroundHid)
        } else if foreground {
            crate::input::skylight::with_foreground_assist_prepared(
                pid as libc::pid_t,
                wid,
                prepare,
                routed_click,
            )
            .map(|assisted| {
                // The helper's bool reports its SPI path, not
                // whether the target's focus was observed.
                if assisted {
                    ElementPointerDelivery::ForegroundAssistedCgEvent
                } else {
                    ElementPointerDelivery::BackgroundCgEvent
                }
            })
        } else {
            prepare()?;
            routed_click().map(|()| ElementPointerDelivery::BackgroundCgEvent)
        }
    }

    fn dispatch(
        &self,
        target: ClickTarget<'_>,
        prior: Option<i32>,
    ) -> anyhow::Result<(AxClickOutcome, bool)> {
        Dispatch::current().check()?;
        if !self.foreground {
            let target = if target.epoch == desktop().snapshot().epoch {
                target
            } else {
                self.element.click_target().ok_or(ObservedIdentityChanged)?
            };
            return perform_ax_click(self, target, prior).map(|outcome| (outcome, false));
        }

        // Activation can change enabled state, identity and the actions
        // offered by the control. Prepare before the exact-focus check.
        let prepare = || {
            crate::input::ax_actions::ensure_ax_action_enabled_after_activation(
                self.element.as_ptr(),
                &self.action,
            )
        };
        let mut outcome = None;
        let action = || {
            let refreshed = self.element.click_target().ok_or(ObservedIdentityChanged)?;
            outcome = Some(perform_ax_click(self, refreshed, prior)?);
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
    fn pixel_target(&self, center: (f64, f64)) -> Option<SelectionPixelTarget> {
        let frame = super::px_frame::resolve_window_px_frame(self.wid).ok()?;
        if !self.foreground {
            super::decide_background_window_action_blocking(
                self.pid,
                self.wid,
                Some(self.element.as_ptr()),
                BackgroundAction::WindowPointer,
                false,
            )
            .ok()?;
        }
        Dispatch::current().check().ok()?;
        ensure_observed_identity(&self.element).ok()?;
        ensure_sheet_target(&self.element).ok()?;
        Some(selection_pixel_target(
            center,
            (frame.bounds.x, frame.bounds.y),
        ))
    }
}

/// What a dispatched AX click did, as far as the driver can tell.
struct AxClickOutcome {
    summary: String,
    needs_webkit_delay: bool,
    /// Set when the element did not advertise the action.
    unadvertised: bool,
    selection_verified: bool,
    selection_via_pixel: bool,
    /// The browser window of a background web press, read just before it.
    page: Option<crate::ax::web_effect::PageProbe>,
    pressed_at: std::time::Instant,
}

impl AxClickOutcome {
    fn verified(summary: String, selection_via_pixel: bool) -> Self {
        Self {
            summary,
            needs_webkit_delay: false,
            unadvertised: false,
            selection_verified: true,
            selection_via_pixel,
            page: None,
            pressed_at: std::time::Instant::now(),
        }
    }

    /// Watch the page of a background web press (blocking), and name the
    /// suspected no-op, if any.
    fn noop_suspicion(&self) -> Option<NoopSuspicion> {
        if self.selection_verified {
            return None;
        }
        if self.unadvertised {
            return Some(NoopSuspicion::UnadvertisedAction);
        }
        let page = self.page.as_ref()?;
        (page.settle(self.pressed_at) == crate::ax::web_effect::PageChange::Unchanged)
            .then_some(NoopSuspicion::BackgroundWebUnchanged)
    }
}

/// `element` is the cached AX element pointer and its snapshot index; `window`
/// is the target (pid, window_id).
///
/// `unadvertised` in the outcome is set when the element did not advertise
/// the action we dispatched: AXUIElementPerformAction returns success
/// regardless. A background press on web content also carries a read of its
/// browser window, so the caller can tell whether the page reacted.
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
/// background pixel click does), then let AppKit settle.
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
    let primed = crate::input::skylight::activate_without_raise_with(pid, click.wid, false);
    if primed {
        std::thread::sleep(std::time::Duration::from_millis(80));
    }
    Ok(primed)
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

/// Wait, off the async executor, until `element` reports `AXFocused` on two
/// reads a few milliseconds apart, or the wait runs out.
///
/// WebKit does not move DOM focus for an AX press on every text input: a
/// `<textarea>` (AXTextArea) takes the press without focusing, so the text
/// typed next goes to whichever field was focused before (in Safari, often the
/// address bar). When the field does not report focus shortly after the press,
/// the driver asks for it with `AXFocused = true` and keeps polling. A field
/// that focuses itself returns as soon as focus is stable; a page that never
/// reports focus costs no more than `cap` (at least [`FOCUS_REQUEST_FLOOR`]).
/// `cap` is the time left of `CUA_DRIVER_WEBKIT_SETTLE_MS`; the caller skips
/// the wait when that knob is `0`.
fn wait_for_web_focus(element: &RetainedElement, cap: std::time::Duration) {
    let cap = cap.max(FOCUS_REQUEST_FLOOR);
    let el = element.as_ptr() as AXUIElementRef;
    let start = std::time::Instant::now();
    let mut attempts = 0u32;
    let mut last_attempt = None;
    let _ = cua_driver_core::pacing::wait_until_stable(
        cap,
        std::time::Duration::from_millis(4),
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
        || start.elapsed(),
        std::thread::sleep,
    );
}

/// Whether an AX press on a text input must wait for the page to move DOM
/// focus (until AX reports focus, capped at 800 ms). Only text inputs inside web content (an `AXWebArea`
/// ancestor) have a DOM focus to settle; waiting on a native field only
/// delays the result. `ancestor_roles` is read only for a text input pressed
/// with `AXPress`.
fn needs_web_focus_settle(
    ax_action: &str,
    role: &str,
    ancestor_roles: impl FnOnce() -> Vec<String>,
) -> bool {
    ax_action == "AXPress"
        && matches!(role, "AXTextField" | "AXTextArea")
        && ancestor_roles().iter().any(|role| role == "AXWebArea")
}

/// The element at `target`'s screen point, owned, when it is `element` or
/// inside it, so a pixel click there lands on `element` rather than on
/// whatever covers it.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef`.
unsafe fn aimed_hit(
    pid: i32,
    target: &SelectionPixelTarget,
    element: AXUIElementRef,
) -> Option<AXUIElementRef> {
    let hit = element_at_screen_position(pid, target.screen_x, target.screen_y)?;
    if crate::fast_path_guard::is_self_or_ancestor(hit, element) {
        return Some(hit);
    }
    CFRelease(hit as CFTypeRef);
    None
}

/// Whether the element under the click point at mouse-down is the one that was
/// there when the click was aimed. Checking only that it sits inside the
/// target would let a child the hover reveals, such as a card's Delete button,
/// take a click meant for the card.
fn hit_unchanged<T>(aimed: &T, now: Option<T>, same: impl Fn(&T, &T) -> bool) -> bool {
    now.is_some_and(|now| same(aimed, &now))
}

/// Roles of `element`'s ancestors, nearest first, up to the window. Bounded so
/// a cyclic or very deep tree cannot stall the click.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef`.
unsafe fn ancestor_roles(element: AXUIElementRef) -> Vec<String> {
    const MAX_DEPTH: usize = 40;
    let mut roles = Vec::new();
    let mut current = copy_element_attr(element, "AXParent");
    while let Some(parent) = current {
        if roles.len() >= MAX_DEPTH {
            CFRelease(parent as CFTypeRef);
            break;
        }
        let role = copy_string_attr(parent, "AXRole").unwrap_or_default();
        let next = copy_element_attr(parent, "AXParent");
        CFRelease(parent as CFTypeRef);
        let is_window = role == "AXWindow";
        roles.push(role);
        if is_window {
            if let Some(next) = next {
                CFRelease(next as CFTypeRef);
            }
            break;
        }
        current = next;
    }
    roles
}

/// Focus a text-entry element for a click, proving it by read-back
/// ([`element_has_keyboard_focus`], the check `type_text` and `press_key` make
/// before they type). When the `AXFocused` write does not stick, a pointer
/// click at the control's centre follows and is checked the same way.
///
/// [`element_has_keyboard_focus`]: crate::input::ax_actions::element_has_keyboard_focus
fn focus_text_entry(
    (element_ptr, idx): (usize, usize),
    (pid, window_id): (i32, u32),
    (role, title): (&str, &str),
    pixel: impl FnOnce() -> Option<SelectionPixelTarget>,
    foreground: bool,
) -> anyhow::Result<AxClickOutcome> {
    let has_focus = |ptr| crate::input::ax_actions::element_has_keyboard_focus(pid, ptr);
    let focused_by_ax = crate::input::ax_actions::with_confirmed_key_focus(
        Some(element_ptr),
        crate::input::ax_actions::focus_element,
        has_focus,
        || Ok(()),
    )
    .is_ok();
    if focused_by_ax {
        return Ok(AxClickOutcome::verified(
            format!(
                "✅ Focused [{idx}] {role} \"{title}\": a text control has no AXPress, so the \
                 click set keyboard focus, confirmed by AX read-back."
            ),
            false,
        ));
    }
    let Some(target) = pixel() else {
        anyhow::bail!(
            "{role} has no AXPress and did not take keyboard focus from an AXFocused write; \
             no pointer route to its centre was available, so nothing else was delivered. \
             Take a fresh snapshot and click it by pixel"
        );
    };
    crate::input::mouse::click_at_xy_with_window_local(
        pid,
        target.screen_x,
        target.screen_y,
        target.window_x,
        target.window_y,
        window_id,
        1,
        &[],
        crate::input::mouse::WindowClickDelivery::from_foreground(foreground),
    )?;
    let focused_by_pointer = crate::input::ax_actions::with_confirmed_key_focus(
        Some(element_ptr),
        |_| Ok(()),
        has_focus,
        || Ok(()),
    )
    .is_ok();
    let (x, y) = (target.screen_x, target.screen_y);
    if focused_by_pointer {
        return Ok(AxClickOutcome::verified(
            format!(
                "✅ Focused [{idx}] {role} \"{title}\" with a pointer click at its centre \
                 ({x:.0}, {y:.0}): the AXFocused write did not stick; focus confirmed by AX \
                 read-back."
            ),
            true,
        ));
    }
    Ok(AxClickOutcome {
        summary: format!(
            "📨 Clicked [{idx}] {role} \"{title}\" at its centre ({x:.0}, {y:.0}), but neither \
             that click nor an AXFocused write gave it keyboard focus; the application still \
             reports another element focused."
        ),
        needs_webkit_delay: false,
        unadvertised: false,
        selection_verified: false,
        selection_via_pixel: true,
        page: None,
        pressed_at: std::time::Instant::now(),
    })
}

fn perform_ax_click(
    click: &ElementClick,
    target: ClickTarget<'_>,
    prior: Option<i32>,
) -> anyhow::Result<AxClickOutcome> {
    let identity = target.identity;
    let advertised = &target.actions;
    let center = target
        .frame
        .and_then(crate::ax::bindings::finite_screen_center);
    let (pid, window_id, idx) = (click.pid, click.wid, click.idx);
    let (foreground, prompt, modifiers) = (click.foreground, click.prompt, &click.modifiers);
    let element_ptr = click.element.as_ptr();
    let element = element_ptr as AXUIElementRef;
    let ax_action = crate::ax::actions::wire_name(advertised, &click.action)?;
    let role = &identity.role;
    let title = identity.title.as_deref().unwrap_or_default();
    let watch_page = watches_page_after_press();
    crate::input::ax_actions::ensure_ax_action_enabled(element_ptr, ax_action)?;

    // A click on an AppKit collection item is frequently represented by a
    // label child or row that does not advertise AXPress. Prefer a bounded,
    // read-back-verified AXSelected write over dispatching a known hollow press
    // or forcing the caller onto a less stable pixel coordinate.
    let unadvertised_press =
        ax_action == "AXPress" && !advertised.iter().any(|action| action == ax_action);
    if unadvertised_press {
        ensure_sheet_target(&click.element)?;
        if target.epoch != desktop().snapshot().epoch {
            ensure_observed_identity(&click.element)?;
        }
        Dispatch::current().admit()?;
        if modifiers.is_empty() {
            if let Some(selected_role) =
                crate::input::ax_actions::select_nearest_container(element_ptr)
            {
                return Ok(AxClickOutcome::verified(
                    format!(
                        "✅ Selected nearest {selected_role} for [{idx}] {role} \"{title}\"; \
                         confirmed AXSelected=true."
                    ),
                    false,
                ));
            }
        }

        let selection = crate::input::ax_actions::capture_nearest_container_selection(element_ptr);
        if let Some((selection, target)) = selection
            .as_ref()
            .and_then(|selection| Some((selection, click.pixel_target(selection.center()?)?)))
        {
            let selected_role = selection.role().to_owned();
            let Some((before, _)) = selection.observe() else {
                anyhow::bail!("selection target stopped exposing AXSelected before delivery");
            };
            let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
            if foreground && !modifier_refs.is_empty() {
                crate::input::mouse::click_at_xy_desktop_with_modifiers_preserving_cursor(
                    prompt,
                    target.screen_x,
                    target.screen_y,
                    1,
                    "left",
                    &modifier_refs,
                )?;
            } else {
                crate::input::mouse::click_at_xy_with_window_local(
                    pid,
                    target.screen_x,
                    target.screen_y,
                    target.window_x,
                    target.window_y,
                    window_id,
                    1,
                    &modifier_refs,
                    crate::input::mouse::WindowClickDelivery::from_foreground(foreground),
                )?;
            }
            // AppKit may publish a transient AXSelected transition while the
            // event queue is still resolving the gesture. Let it settle before
            // accepting a candidate, then require the same state to survive a
            // second observation. A modified selection additionally preserves
            // every peer that was selected before delivery.
            std::thread::sleep(SELECTION_READBACK_SETTLE);
            let deadline = std::time::Instant::now() + SELECTION_READBACK_TIMEOUT;
            let mut last_observation = None;
            loop {
                if let Some((after, peers_preserved)) = selection.observe() {
                    last_observation = Some((after, peers_preserved));
                    let verified = selection_readback_confirms(
                        before,
                        after,
                        !modifiers.is_empty(),
                        peers_preserved,
                    );
                    if verified {
                        std::thread::sleep(SELECTION_READBACK_STABILITY);
                        if let Some((stable_after, stable_peers_preserved)) = selection.observe() {
                            last_observation = Some((stable_after, stable_peers_preserved));
                            if stable_after == after
                                && selection_readback_confirms(
                                    before,
                                    stable_after,
                                    !modifiers.is_empty(),
                                    stable_peers_preserved,
                                )
                            {
                                return Ok(AxClickOutcome::verified(
                                    format!(
                                        "✅ Selected nearest {selected_role} for [{idx}] {role} \
                                         \"{title}\"; AX selection write was unavailable, so a \
                                         coordinate click was delivered and confirmed by stable \
                                         AXSelected read-back."
                                    ),
                                    true,
                                ));
                            }
                        }
                    }
                }
                if std::time::Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(SELECTION_READBACK_POLL);
            }
            if modifiers.is_empty() {
                anyhow::bail!(
                    "coordinate click did not produce a stable AXSelected transition; \
                     last_readback={last_observation:?}; retry after a fresh snapshot"
                );
            }
            anyhow::bail!(
                "foreground modified coordinate click did not produce a stable AXSelected \
                 transition while preserving the prior selection; \
                 before_selected={before}, last_readback={last_observation:?}; \
                 take a fresh snapshot before retrying"
            );
        }

        // Nothing selectable around this element. A text-entry role has no
        // AXPress: its click means "put the caret here", so focus it instead
        // of pressing an action it does not have. Any selectable ancestor
        // keeps the selection path, even when its pixel route was refused,
        // so clicking a Finder filename label never enters rename mode.
        if modifiers.is_empty() && is_text_entry_role(role) && selection.is_none() {
            return focus_text_entry(
                (element_ptr, idx),
                (pid, window_id),
                (role, title),
                || center.and_then(|point| click.pixel_target(point)),
                foreground,
            );
        }

        // An overlay can cover the centre without changing the element's AX
        // identity, before the click or once the cursor primer hovers it. The
        // element under the point is pinned here and must still be there right
        // before mouse-down; on a miss no button event reaches it and the AX
        // press below runs instead.
        let web_pixel = center
            .filter(|_| {
                modifiers.is_empty()
                    && press_is_hollow(advertised, || {
                        super::type_text::target_in_web_area(
                            pid,
                            Some((element_ptr, None)),
                            Some(window_id),
                        )
                    })
            })
            .and_then(|point| click.pixel_target(point));
        if let Some((target, aimed)) = web_pixel
            .and_then(|target| unsafe { aimed_hit(pid, &target, element) }.map(|hit| (target, hit)))
        {
            let still_aimed = || unsafe {
                let now = element_at_screen_position(pid, target.screen_x, target.screen_y);
                let same = hit_unchanged(&aimed, now, |a, b| {
                    CFEqual(*a as CFTypeRef, *b as CFTypeRef) != 0
                });
                if let Some(now) = now {
                    CFRelease(now as CFTypeRef);
                }
                same
            };
            let pressed_at = std::time::Instant::now();
            let clicked = crate::input::mouse::click_at_xy_with_window_local_if(
                pid,
                target.screen_x,
                target.screen_y,
                target.window_x,
                target.window_y,
                window_id,
                crate::input::mouse::WindowClickDelivery::from_foreground(foreground),
                &still_aimed,
            );
            unsafe { CFRelease(aimed as CFTypeRef) };
            if clicked? {
                return Ok(AxClickOutcome {
                    summary: format!(
                        "✅ Posted a click at the center of [{idx}] {role} \"{title}\": this web \
                         content does not advertise AXPress, so the press would be a no-op \
                         (not driver-verified). Check a fresh screenshot; if the page did not \
                         react, click by pixel (x,y) off that screenshot."
                    ),
                    needs_webkit_delay: false,
                    unadvertised: false,
                    selection_verified: false,
                    selection_via_pixel: true,
                    page: None,
                    pressed_at,
                });
            }
        }
    }

    let read_value = || unsafe {
        crate::ax::bindings::copy_stringish_attr(element, "AXValue").map(|value| value.state_value)
    };
    let toggle_before = is_toggle_press(ax_action, role, advertised)
        .then(read_value)
        .flatten();
    let window_before = (ax_action == "AXOpen" && advertised.iter().any(|a| a == "AXOpen"))
        .then(|| unsafe { window_before_open(element) })
        .flatten();
    let primed = !foreground && prime_key_window_for_background_press(click, ax_action, prior)?;
    let web_window = ensure_sheet_target(&click.element)?;
    let probe = watch_page && !foreground && ax_action == "AXPress" && web_window.is_some();
    let page = web_window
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
    if unadvertised_press
        || primed
        || probe
        || menu_wait
        || role == "AXMenuButton"
        || target.epoch != desktop().snapshot().epoch
    {
        ensure_observed_identity(&click.element)?;
        crate::input::ax_actions::ensure_ax_action_enabled(element_ptr, ax_action)?;
    }
    // A cached owner cannot prove this window was still open at the
    // press. Only a transition can turn an error into a verified close.
    let window_open_before_press =
        !window_closed(crate::windows::describe_window(window_id).as_ref());
    Dispatch::current().admit()?;
    let pressed_at = std::time::Instant::now();
    let err = unsafe { crate::ax::bindings::perform_action(element, ax_action) };
    if err != crate::ax::bindings::kAXErrorSuccess {
        if let Some((now, before)) = window_before.as_ref().and_then(|(window, before)| {
            unsafe { replaced_by_open(element, err, window, before) }.map(|now| (now, before))
        }) {
            return Ok(AxClickOutcome {
                summary: format!(
                    "✅ Performed AXOpen on [{idx}] {role} \"{title}\"; the element no longer \
                     exists and the window title is now \"{now}\" (was \"{before}\"), although \
                     the app returned AX error {err}. Take a fresh snapshot before acting again."
                ),
                needs_webkit_delay: false,
                unadvertised: false,
                selection_verified: false,
                selection_via_pixel: false,
                page: None,
                pressed_at,
            });
        }
        // Checked before the row-selection fallback, which writes AXSelected
        // on an ancestor: a toggle whose press landed needs no other write.
        if let Some(before) = toggle_before.filter(|_| press_error_may_have_acted(err)) {
            if let Some(now) = settled_value(
                |now| toggle_press_shows(role, &before, now),
                read_value,
                SELECTION_READBACK_TIMEOUT,
                SELECTION_READBACK_POLL,
                SELECTION_READBACK_STABILITY,
            ) {
                return Ok(AxClickOutcome::verified(
                    format!(
                        "✅ Performed {ax_action} on [{idx}] {role} \"{title}\"; AXValue is now \
                         {now} (was {before}) on two reads, although the app returned AX error \
                         {err}."
                    ),
                    false,
                ));
            }
        }
        // Finder rows can advertise a press that fails. Only try a
        // selection if we haven't already tried it, and the failed press
        // hasn't closed the window, opened a sheet or invalidated the row.
        if ax_action == "AXPress"
            && !unadvertised_press
            && modifiers.is_empty()
            && click.element.observed_identity_is_current()
            && ensure_sheet_target(&click.element).is_ok()
            && Dispatch::current().admit().is_ok()
        {
            if let Some(selected_role) =
                crate::input::ax_actions::select_nearest_container(element_ptr)
            {
                return Ok(AxClickOutcome::verified(
                    format!(
                        "✅ Selected nearest {selected_role} for [{idx}] {role} \"{title}\" \
                         after AXPress returned {err}; confirmed AXSelected=true."
                    ),
                    false,
                ));
            }
        }
        // A button that closes its own window (a dialog's OK, an open panel's
        // Open) or opens an attached/nested modal sheet over it (e.g. a Save
        // button raising an "already exists — Replace?" confirmation sheet) can
        // return an AX error before the app answers. Because `ensure_sheet_target`
        // proved no sheet blocked `element` immediately before `perform_action`,
        // either transition within the single read-back window shows the press
        // ran; reporting it as failed invites a dangerous retry.
        let check_opened_sheet = press_error_may_have_opened_sheet(err);
        if let Some(outcome) = press_window_outcome(window_open_before_press, || {
            press_window_outcome_within(
                || !window_closed(crate::windows::describe_window(window_id).as_ref()),
                || {
                    check_opened_sheet
                        && matches!(
                            crate::ax::exact_target::sheet_target(&click.element),
                            Some(crate::ax::exact_target::SheetTarget::Blocked)
                        )
                },
                SELECTION_READBACK_TIMEOUT,
                SELECTION_READBACK_POLL,
            )
        }) {
            let summary = match outcome {
                ErroringPressWindowOutcome::Closed => format!(
                    "Performed {ax_action} on [{idx}] {role} \"{title}\"; its window {window_id} \
                     closed, although the app returned AX error {err}. Read the app's windows \
                     before acting again."
                ),
                ErroringPressWindowOutcome::OpenedSheet => format!(
                    "Performed {ax_action} on [{idx}] {role} \"{title}\"; a modal sheet opened \
                     over window {window_id}, although the app returned AX error {err}. Read the \
                     app's windows before acting again."
                ),
            };
            return Ok(AxClickOutcome {
                summary,
                needs_webkit_delay: false,
                unadvertised: false,
                selection_verified: false,
                selection_via_pixel: false,
                page: None,
                pressed_at,
            });
        }
        anyhow::bail!("AXUIElementPerformAction({ax_action}) returned {err}");
    }

    let mut summary = format!("✅ Performed {ax_action} on [{idx}] {role} \"{title}\".");

    // The app publishes the menu after the press returns; wait so a snapshot
    // taken right after this call finds its items.
    let menu_opened = menu_wait.then(|| {
        menu_appeared(
            |deadline| unsafe { menu_beside(element, deadline) },
            MENU_OPEN_TIMEOUT,
            SELECTION_READBACK_POLL,
        )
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

    // AXPopUpButton: list available options, redirect to set_value.
    if role == "AXPopUpButton" {
        let children = unsafe { copy_children(element) };
        if !children.is_empty() {
            let options: Vec<String> = children
                .iter()
                .filter_map(|&child| {
                    let t = unsafe { copy_string_attr(child, "AXTitle") }.unwrap_or_default();
                    let v = unsafe { copy_string_attr(child, "AXValue") }.unwrap_or_default();
                    if t.is_empty() && v.is_empty() {
                        return None;
                    }
                    Some(if v.is_empty() || v == t {
                        format!("\"{t}\"")
                    } else {
                        format!("\"{t}\" (value: {v})")
                    })
                })
                .collect();
            for &child in &children {
                unsafe {
                    CFRelease(child as _);
                }
            }

            if !options.is_empty() {
                let opt_list = options.join(", ");
                summary.push_str(
                    "\n\nThis is a popup/select button; its menu is open. Choose an item \
                     by clicking its AXMenuItem from a fresh get_window_state, or select \
                     in one call with:\n  set_value(pid, element_token, value)\n\
                     Available options: [",
                );
                summary.push_str(&opt_list);
                summary.push(']');
            }
        }
    }

    // Advertised-action warning: non-fatal but surfaces likely no-ops. Also the
    // machine-readable `suspected_noop` signal returned to the caller.
    let unadvertised = !advertised.iter().any(|action| action == ax_action);
    if unadvertised {
        let adv_list = if advertised.is_empty() {
            "none".into()
        } else {
            advertised.join(", ")
        };
        summary.push_str(&format!(
            "\n⚠️ Element does not advertise {ax_action} (actions: {adv_list}). \
             Action may have been a no-op."
        ));
    }

    // DOM focus settle: 800 ms for text inputs in web content (returned to the
    // async caller). A native text field has no DOM focus to wait for.
    let needs_webkit_delay =
        needs_web_focus_settle(ax_action, role, || unsafe { ancestor_roles(element) });

    if let Some((x, y)) = center {
        crate::cursor::overlay::send_command(
            click.cursor_key.clone(),
            cursor_overlay::OverlayCommand::ClickPulse { x, y },
        );
    }
    Ok(AxClickOutcome {
        summary,
        needs_webkit_delay,
        unadvertised,
        selection_verified: menu_opened == Some(true),
        selection_via_pixel: false,
        page,
        pressed_at,
    })
}

#[cfg(test)]
mod hollow_press_tests {
    use super::{hit_unchanged, press_is_hollow};

    /// A card whose hover reveals a Delete button over the aimed point: the
    /// button is inside the card, but it is not what the click was aimed at.
    #[test]
    fn a_child_the_hover_reveals_does_not_take_the_click() {
        let (label, delete_button) = ("card label", "delete button");
        let same = |a: &&str, b: &&str| a == b;
        assert!(hit_unchanged(&label, Some(label), same));
        assert!(!hit_unchanged(&label, Some(delete_button), same));
        assert!(!hit_unchanged(&label, None, same));
    }

    #[test]
    fn only_an_unadvertised_press_on_a_hollow_surface_is_replaced() {
        let unadvertised = vec!["AXShowMenu".to_owned(), "AXScrollToVisible".to_owned()];
        let advertised = vec!["AXPress".to_owned(), "AXShowMenu".to_owned()];
        // Web content without AXPress: the press would be a no-op.
        assert!(press_is_hollow(&unadvertised, || true));
        // A native element without AXPress keeps the AX press it may still honor.
        assert!(!press_is_hollow(&unadvertised, || false));
        // An advertised press is trusted, and the surface is never probed for it.
        assert!(!press_is_hollow(&advertised, || panic!(
            "probed an advertised press"
        )));
    }
}

#[cfg(test)]
mod web_focus_settle_tests {
    use super::{focus_request_due, needs_web_focus_settle};
    use std::time::Duration;

    fn roles(list: &[&str]) -> impl FnOnce() -> Vec<String> {
        let list: Vec<String> = list.iter().map(|role| (*role).to_owned()).collect();
        move || list
    }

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
        assert!(needs_web_focus_settle(
            "AXPress",
            "AXTextField",
            roles(&["AXGroup", "AXWebArea", "AXScrollArea", "AXWindow"])
        ));
        assert!(needs_web_focus_settle(
            "AXPress",
            "AXTextArea",
            roles(&["AXWebArea", "AXWindow"])
        ));
    }

    #[test]
    fn a_native_text_input_does_not_wait() {
        assert!(!needs_web_focus_settle(
            "AXPress",
            "AXTextField",
            roles(&["AXGroup", "AXScrollArea", "AXWindow"])
        ));
        assert!(!needs_web_focus_settle("AXPress", "AXTextArea", roles(&[])));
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
    use super::{selection_pixel_target, selection_readback_confirms};

    #[test]
    fn selection_pixel_uses_container_center_in_both_coordinate_spaces() {
        let target = selection_pixel_target((360.0, 240.0), (100.0, 80.0));
        assert_eq!(target.screen_x, 360.0);
        assert_eq!(target.screen_y, 240.0);
        assert_eq!(target.window_x, 260.0);
        assert_eq!(target.window_y, 160.0);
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

// ── Tests ────────────────────────────────────────────────────────────────────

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
    selection_verified: bool,
    suspicion: Option<NoopSuspicion>,
    changes: &crate::window_change_detector::Changes,
) -> Value {
    let suspicion = suspicion.filter(|_| !selection_verified && changes.new_windows.is_empty());
    let mut structured = serde_json::json!({
        "path": path,
        "verified": selection_verified,
        "effect": if selection_verified {
            "confirmed"
        } else if suspicion.is_some() {
            "suspected_noop"
        } else {
            "unverifiable"
        },
    });
    changes.add_window_identity(&mut structured);
    if selection_verified {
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

    /// #6082: the wait ends at the first read that shows a menu, and a press
    /// that opens none gives up at the timeout without failing.
    #[test]
    fn menu_wait_returns_once_a_menu_appears() {
        let poll = std::time::Duration::from_millis(1);
        let mut reads = 0;
        assert!(menu_appeared(
            |_| {
                reads += 1;
                reads >= 3
            },
            std::time::Duration::from_secs(5),
            poll,
        ));
        assert_eq!(reads, 3);

        let started = std::time::Instant::now();
        let timeout = std::time::Duration::from_millis(30);
        assert!(!menu_appeared(|_| false, timeout, poll));
        assert!(started.elapsed() >= timeout);
    }

    /// #6082: the wait hands every read its deadline and never sleeps past
    /// it, so a long poll interval cannot stretch the bound.
    #[test]
    fn menu_wait_stays_within_its_deadline() {
        let timeout = std::time::Duration::from_millis(30);
        let started = std::time::Instant::now();
        let mut deadlines = Vec::new();
        assert!(!menu_appeared(
            |deadline| {
                deadlines.push(deadline);
                false
            },
            timeout,
            std::time::Duration::from_secs(5),
        ));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert!(deadlines.windows(2).all(|d| d[0] == d[1]));
    }

    /// A press the driver confirmed, or one it has no evidence against, never
    /// reads as a no-op.
    #[test]
    fn noop_suspicion_needs_evidence() {
        let outcome = |unadvertised, selection_verified| AxClickOutcome {
            summary: String::new(),
            needs_webkit_delay: false,
            unadvertised,
            selection_verified,
            selection_via_pixel: false,
            page: None,
            pressed_at: std::time::Instant::now(),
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
        assert_eq!(
            press_window_outcome(true, || Some(ErroringPressWindowOutcome::Closed)),
            Some(ErroringPressWindowOutcome::Closed)
        );
        assert_eq!(
            press_window_outcome(true, || Some(ErroringPressWindowOutcome::OpenedSheet)),
            Some(ErroringPressWindowOutcome::OpenedSheet)
        );
        assert_eq!(press_window_outcome(true, || None), None);
        // Already gone before the press: not its doing, and not even polled.
        assert_eq!(
            press_window_outcome(false, || panic!(
                "a window missing before the press must not be polled"
            )),
            None
        );
    }

    #[test]
    fn a_hidden_window_is_still_open_and_only_a_missing_one_is_closed() {
        let open = crate::windows::WindowDescription {
            window_id: 7,
            pid: 42,
            app_name: "App".into(),
            title: "Open".into(),
            bounds: crate::windows::WindowBounds {
                x: 0.,
                y: 0.,
                width: 400.,
                height: 300.,
            },
            layer: 8,
            is_on_screen: true,
            alpha: 1.0,
        };
        assert!(!window_closed(Some(&open)));
        let ordered_out = crate::windows::WindowDescription {
            is_on_screen: false,
            ..open.clone()
        };
        assert!(!window_closed(Some(&ordered_out)));
        let transparent = crate::windows::WindowDescription {
            is_on_screen: false,
            alpha: 0.0,
            ..open
        };
        assert!(!window_closed(Some(&transparent)));
        assert!(window_closed(None));
    }

    #[test]
    fn a_window_that_closes_or_opens_a_sheet_late_counts_and_an_unchanged_one_does_not() {
        let tick = std::time::Duration::from_millis(1);
        let mut close_reads = 0;
        assert_eq!(
            press_window_outcome_within(
                || {
                    close_reads += 1;
                    close_reads < 3
                },
                || false,
                std::time::Duration::from_millis(200),
                tick,
            ),
            Some(ErroringPressWindowOutcome::Closed)
        );
        let mut sheet_reads = 0;
        assert_eq!(
            press_window_outcome_within(
                || true,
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
            press_window_outcome_within(
                || false,
                || panic!("a closed window must return Closed before checking sheet state"),
                std::time::Duration::from_millis(200),
                tick,
            ),
            Some(ErroringPressWindowOutcome::Closed)
        );
        assert_eq!(
            press_window_outcome_within(
                || true,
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
                err,
                "findme",
                || {
                    reads += 1;
                    reads > gone_after
                },
                || Some(after.to_string()),
                timeout,
                ms(1),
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
                    err,
                    "findme",
                    || panic!("probed after {err}"),
                    || panic!("probed after {err}"),
                    ms(30),
                    ms(1),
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
            settled_value(shows, || reads.next().flatten(), zero, zero, zero)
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
        let d = def();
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

    /// Bench v2: re-posting the focus record to a user window that stayed key
    /// re-activated the user's app after every background pixel click.
    #[test]
    fn user_focus_record_only_when_focus_moved() {
        assert!(!user_focus_needs_restore(false, true, Some(7), 7));
        assert!(!user_focus_needs_restore(false, true, None, 7));
        assert!(!user_focus_needs_restore(false, false, Some(42), 7));
        assert!(user_focus_needs_restore(false, true, Some(42), 7));
        assert!(user_focus_needs_restore(true, false, Some(7), 7));
    }

    /// The no-foreground contract must not depend on the private activation
    /// recipe reporting full success. If that recipe is unavailable or only
    /// partially succeeds but the target is nevertheless observed frontmost,
    /// restore the user's prior app.
    #[test]
    fn failed_private_activation_still_restores_observed_target_focus() {
        assert_eq!(
            background_pixel_restore_pid(
                PixelActivationPolicy::AllowTargetWithoutRaise,
                Some(7),
                42,
                Some(42),
            ),
            Some(7)
        );

        assert_eq!(
            background_pixel_restore_pid(
                PixelActivationPolicy::AllowTargetWithoutRaise,
                Some(7),
                42,
                Some(99),
            ),
            None,
            "do not overwrite an unrelated app that became frontmost"
        );
        assert_eq!(
            background_pixel_restore_pid(
                PixelActivationPolicy::SuppressTarget,
                Some(7),
                42,
                Some(42),
            ),
            None,
            "strict-suppression paths retain their existing ownership"
        );
    }

    #[test]
    fn occluded_refusal_keeps_its_own_fast_path_payload_when_annotated() {
        let mut fast_path = Some(serde_json::json!({
            "mode": "guard",
            "verified": "pixels",
            "target_class": "sparse",
            "check_ms": 1.2,
        }));
        let error = anyhow::Error::new(crate::fast_path_guard::Occluded::for_test(
            42,
            7,
            "target window is no longer on screen",
            251.3,
        ))
        .context("foreground activation returned occlusion error");

        let mut result = pixel_delivery_error_result(
            &error,
            PixelClickRoute::ForegroundHid,
            "click",
            Some(7),
            &mut fast_path,
        );
        assert_eq!(fast_path, None);
        crate::fast_path_guard::annotate(&mut result, fast_path);

        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["reason"], "occluded");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["detail"], "target window is no longer on screen");
        assert_eq!(structured["fast_path"]["check_ms"], 251.3);
        assert!(structured["fast_path"].get("verified").is_none());
        assert!(structured["fast_path"].get("target_class").is_none());
    }

    #[test]
    fn shadow_occlusion_replaces_ok_summary_but_keeps_earlier_would_refuse() {
        let occlusion = serde_json::json!({
            "mode": "shadow",
            "verified": "window",
            "check_ms": 12.0,
            "would_refuse": "occluded",
            "detail": "another app's window is at the point",
        });
        let mut passed = Some(serde_json::json!({
            "mode": "shadow",
            "verified": "pixels",
            "check_ms": 1.5,
        }));
        apply_shadow_occlusion(&mut passed, occlusion.clone());
        assert_eq!(passed.as_ref().unwrap()["would_refuse"], "occluded");

        let mut earlier_refuse = Some(serde_json::json!({
            "mode": "shadow",
            "verified": "pixels",
            "check_ms": 1.5,
            "would_refuse": "region_changed",
            "detail": "pixels shifted",
        }));
        apply_shadow_occlusion(&mut earlier_refuse, occlusion);
        assert_eq!(
            earlier_refuse.as_ref().unwrap()["would_refuse"],
            "region_changed"
        );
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

        assert!(
            hit_test_press_result(&HitTestPress::Missed, false, &Changes::no_change()).is_none()
        );
        assert!(
            hit_test_press_result(&HitTestPress::Missed, true, &Changes::no_change()).is_none()
        );

        let quiet = hit_test_press_result(&HitTestPress::Acted, false, &Changes::no_change())
            .expect("acted result");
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
        let fg_result = hit_test_press_result(&HitTestPress::Acted, false, &fg_changed)
            .expect("acted result with foreground change");
        assert!(text_of(&fg_result).ends_with(&fg_changed.result_suffix()));
        assert!(text_of(&fg_result).contains("different app to become frontmost"));

        let opened = Changes {
            new_windows: vec![window(11)],
            ..Changes::no_change()
        };
        let opened_result = hit_test_press_result(&HitTestPress::Acted, false, &opened)
            .expect("acted result with new window");
        assert!(text_of(&opened_result).ends_with(&opened.result_suffix()));
        assert_eq!(
            opened_result.structured_content.as_ref().unwrap()["new_windows"][0]["window_id"],
            11
        );

        let earlier = Changes {
            earlier_new_windows: vec![window(12)],
            ..Changes::no_change()
        };
        let focused = hit_test_press_result(&HitTestPress::Acted, true, &earlier)
            .expect("focused result with earlier window");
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
        let popup_quiet = hit_test_press_result(&popup, false, &Changes::no_change())
            .expect("popup unchanged result");
        assert!(text_of(&popup_quiet).contains(BACKGROUND_WEB_NOOP_NOTE));
        assert_eq!(
            popup_quiet.structured_content.as_ref().unwrap()["effect"],
            "suspected_noop"
        );
        assert_eq!(
            popup_quiet.structured_content.as_ref().unwrap()["escalation"]["recommended"],
            "foreground"
        );

        let popup_earlier = hit_test_press_result(&popup, false, &earlier)
            .expect("popup unchanged with earlier window");
        assert!(text_of(&popup_earlier).contains(BACKGROUND_WEB_NOOP_NOTE));
        assert!(text_of(&popup_earlier).ends_with(&earlier.result_suffix()));
        assert_eq!(
            popup_earlier.structured_content.as_ref().unwrap()["effect"],
            "suspected_noop"
        );

        let popup_opened =
            hit_test_press_result(&popup, false, &opened).expect("popup result with new window");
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
        assert!(should_run_px_hit_test(false, false, "left", 1, &none));
        assert!(!should_run_px_hit_test(true, false, "left", 1, &none));
        assert!(!should_run_px_hit_test(false, true, "left", 1, &none));
        assert!(!should_run_px_hit_test(false, false, "right", 1, &none));
        assert!(!should_run_px_hit_test(false, false, "left", 2, &none));
        assert!(!should_run_px_hit_test(false, false, "left", 1, &cmd));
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
    fn resolve_link_window_local_translates_and_rejects_outside_or_invalid_bounds() {
        let bounds = crate::windows::WindowBounds {
            x: 200.0,
            y: 120.0,
            width: 440.0,
            height: 172.0,
        };
        assert_eq!(
            resolve_link_window_local((350.0, 200.0), &bounds),
            Some((150.0, 80.0))
        );
        // Exact edges are accepted.
        assert_eq!(
            resolve_link_window_local((200.0, 120.0), &bounds),
            Some((0.0, 0.0))
        );
        assert_eq!(
            resolve_link_window_local((640.0, 292.0), &bounds),
            Some((440.0, 172.0))
        );
        // Negative origin on a secondary display.
        let left_display = crate::windows::WindowBounds {
            x: -1000.0,
            y: -200.0,
            width: 400.0,
            height: 300.0,
        };
        assert_eq!(
            resolve_link_window_local((-900.0, -50.0), &left_display),
            Some((100.0, 150.0))
        );
        // Outside frame or non-finite values are refused.
        for outside in [
            (199.9, 200.0),
            (640.1, 200.0),
            (350.0, 119.9),
            (350.0, 292.1),
            (f64::NAN, 200.0),
            (350.0, f64::INFINITY),
        ] {
            assert_eq!(
                resolve_link_window_local(outside, &bounds),
                None,
                "{outside:?}"
            );
        }
        let nan_origin = crate::windows::WindowBounds {
            x: f64::NAN,
            ..bounds
        };
        assert_eq!(resolve_link_window_local((350.0, 200.0), &nan_origin), None);
        let zero_size = crate::windows::WindowBounds {
            width: 0.0,
            ..bounds
        };
        assert_eq!(resolve_link_window_local((200.0, 200.0), &zero_size), None);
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

        let sheet_err = anyhow::Error::new(SheetBlockedTarget).context("wrapped");
        let sheet = element_dispatch_refusal(42, 7, true, &sheet_err).expect("sheet refusal");
        assert_eq!(
            sheet.structured_content.unwrap()["refusal"]["code"],
            "stale_element_token"
        );

        let id_err = anyhow::Error::new(ObservedIdentityChanged).context("wrapped");
        let id = element_dispatch_refusal(42, 7, false, &id_err).expect("identity refusal");
        assert_eq!(
            id.structured_content.unwrap()["refusal"]["code"],
            "stale_element_token"
        );

        let disabled_err = anyhow::Error::new(crate::input::ax_actions::ElementDisabled {
            action: "AXPress".into(),
        })
        .context("wrapped");
        let disabled =
            element_dispatch_refusal(42, 7, true, &disabled_err).expect("disabled refusal");
        assert_eq!(
            disabled.structured_content.unwrap()["code"],
            "element_disabled"
        );

        let text = |result: &ToolResult| match &result.content[0] {
            cua_driver_core::protocol::Content::Text { text, .. } => text.clone(),
            _ => panic!("expected text ToolResult"),
        };

        let clipped_err = anyhow::Error::new(LinkPointRefusal::ClippedByViewport {
            label: "[3] AXLink \"Manage\"".into(),
            viewport_role: "AXScrollArea".into(),
            local_x: 50.0,
            local_y: -20.0,
            width: 300.0,
            height: 200.0,
        })
        .context("wrapped");
        let clipped = element_dispatch_refusal(42, 7, true, &clipped_err).expect("clipped refusal");
        assert_eq!(clipped.is_error, Some(true));
        let clipped_text = text(&clipped);
        assert!(clipped_text.contains("AXScrollArea"), "{clipped_text}");
        assert!(
            clipped_text.contains("Scroll it into view"),
            "{clipped_text}"
        );

        let missing_win_err = anyhow::Error::new(LinkPointRefusal::WindowNotFound { window_id: 7 });
        assert!(element_dispatch_refusal(42, 7, true, &missing_win_err).is_some());

        let missing_center_err = anyhow::Error::new(LinkPointRefusal::MissingCenter {
            label: "[3] AXLink".into(),
        });
        let missing_center = element_dispatch_refusal(42, 7, false, &missing_center_err)
            .expect("missing center refusal");
        assert!(text(&missing_center).contains("Scroll it into view"));

        let outside_win_err = anyhow::Error::new(LinkPointRefusal::OutsideWindow {
            label: "[3] AXLink".into(),
            window_id: 7,
            local_x: -5.0,
            local_y: 10.0,
            width: 300.0,
            height: 200.0,
        });
        let outside_win = element_dispatch_refusal(42, 7, true, &outside_win_err)
            .expect("outside window refusal");
        assert!(text(&outside_win).contains("outside window 7"));

        assert!(element_dispatch_refusal(42, 7, false, &anyhow::anyhow!("other")).is_none());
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
                        &link,
                        pt,
                        |&id| tree[id].parent,
                        |&id| tree[id].role.map(str::to_owned),
                        |&id| tree[id].rect,
                        |a, b| a == b,
                    )
                },
            )
        };

        // Visible inside scroll area succeeds and returns both screen and window-local coords.
        assert_eq!(
            resolve(4, Some((250.0, 250.0))),
            Ok(ResolvedPixelPoint {
                screen_x: 250.0,
                screen_y: 250.0,
                win_local_x: 150.0,
                win_local_y: 150.0,
            })
        );
        // Scrolled behind toolbar (y=130) or footer (y=460) — still inside WindowBounds,
        // but clipped by enclosing AXScrollArea.
        for scrolled_out in [
            (250.0, 130.0),
            (250.0, 159.9),
            (250.0, 440.0),
            (250.0, 460.0),
        ] {
            let err = resolve(4, Some(scrolled_out)).expect_err("must refuse clipped link");
            assert!(
                matches!(err, LinkPointRefusal::ClippedByViewport { ref viewport_role, .. } if viewport_role == "AXScrollArea"),
                "{scrolled_out:?}: {err:?}"
            );
            assert!(err.to_string().contains("Scroll it into view"), "{err}");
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
        assert!(matches!(
            resolve(10, Some((250.0, 420.0))),
            Err(LinkPointRefusal::ClippedByViewport { ref viewport_role, .. }) if viewport_role == "AXWebArea"
        ));
        // Walk stops at AXSheet boundary.
        assert!(resolve(12, Some((250.0, 130.0))).is_ok());
        // Missing center, missing window, and outside window bounds refuse cleanly.
        assert!(matches!(
            resolve(4, None),
            Err(LinkPointRefusal::MissingCenter { .. })
        ));
        assert!(matches!(
            resolve(4, Some((f64::NAN, 250.0))),
            Err(LinkPointRefusal::MissingCenter { .. })
        ));
        assert!(matches!(
            resolve_link_point_with("[1] AXLink", 7, Some((250.0, 250.0)), None, |_| None),
            Err(LinkPointRefusal::WindowNotFound { window_id: 7 })
        ));
        assert!(matches!(
            resolve(4, Some((50.0, 250.0))),
            Err(LinkPointRefusal::OutsideWindow { window_id: 7, .. })
        ));
    }
}

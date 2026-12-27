// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `OsBackend::click`, in two paths:
//!
//! * **Element** (`element_token`): one AX action on the retained element. It
//!   needs neither the pointer nor the front app. A press on a text field in web
//!   content waits for the page to focus it, a press that opens a menu waits
//!   until the menu is in the tree, and a link without an `AXPress` is handed to
//!   the pixel path.
//! * **Pixel** (`x`, `y`): a mouse event at a point of an admitted window. In the
//!   background it goes to the target's process and leaves the pointer and the
//!   user's focus alone; `delivery_mode:"foreground"` fronts the exact window,
//!   clicks through the HID tap and hands the focus back.

use crate::ax::exact_target::{sheet_target, Host, SheetTarget};
use crate::ax::snapshot::{ClickTarget, RetainedElement};

use cua_driver_core::action_record::{
    ActionEffect, ActionTransport, ActualDelivery, EscalationKind, EvidenceKind,
};
use cua_driver_core::background_input::BackgroundAction;
use cua_driver_core::desktop_state::{desktop, spawn_blocking, Dispatch};
use cua_driver_core::interactive_input::PointerButton;
use cua_driver_core::os_backend::{Click, DeliveryOutcome, Input, Refusal};
use serde_json::json;
use std::time::{Duration, Instant};

use crate::apps;
use crate::ax::bindings::{
    ancestry, copy_bool_attr, copy_children, copy_element_attr, copy_string_attr,
    element_at_screen_position, is_self_or_ancestor, kAXErrorSuccess, perform_action,
    AXUIElementRef, Ax,
};
use crate::events::{AxSignal, AxWait};
use crate::input::mouse::{button_named, click_desktop, click_pid, Aim, PidClick};
use crate::key_focus_guard::{stacked, KEY_FOCUS};
use crate::window_change_detector::{Changes, WindowChangeDetector};
use crate::windows::ActionWindowSnapshot;
use cua_driver_core::security_prompt::PromptInput;
use cursor_overlay::{CursorRegistry, OverlayCommand, OVERLAY};

use super::action_common::{
    input_refusal, run_guarded, run_input, BackgroundPixelFocus, KnownTarget,
};
use super::pixel_route::PixelClickRoute;
use super::ToolState;

/// Clicks slower than this are logged as warnings, the others at debug level.
const SLOW_CLICK_LOG_MS: u64 = 1_000;

/// How long each step of a click took. `ActionResult` has a closed output
/// schema, so this goes to the log only.
struct ClickLog {
    started: Instant,
    kind: &'static str,
    steps: Vec<(&'static str, u64)>,
}

impl ClickLog {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            kind: "pixel",
            steps: Vec::new(),
        }
    }

    fn step(&mut self, name: &'static str, since: Instant) {
        self.steps.push((name, since.elapsed().as_millis() as u64));
    }

    fn write(self, pid: u32, window_id: Option<u64>, ok: bool) {
        let total_ms = self.started.elapsed().as_millis() as u64;
        let Self { kind, steps, .. } = self;
        if total_ms > SLOW_CLICK_LOG_MS {
            tracing::warn!(pid, window_id, kind, ok, total_ms, steps_ms = ?steps, "slow click");
        } else {
            tracing::debug!(pid, window_id, kind, ok, total_ms, steps_ms = ?steps, "click");
        }
    }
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
    fn refusal(&self) -> Refusal {
        let message = self.to_string();
        let fields = json!({
            "status": "refused",
            "refusal": {"code": "stale_element_token", "message": message},
        });
        Refusal::reported(message, fields)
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
fn click_refusal(pid: i32, wid: u32, foreground: bool, error: &anyhow::Error) -> Option<Refusal> {
    if let Some(stale) = error.downcast_ref::<StaleTarget>() {
        return Some(stale.refusal());
    }
    if let Some(refusal) = error.downcast_ref::<LinkPointRefusal>() {
        return Some(refusal.refusal());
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
    fn refusal(&self) -> Refusal {
        match *self {
            Self::WindowNotFound { window_id } => {
                super::px_frame::refusal(&super::px_frame::PxFrameError::WindowNotFound {
                    window_id,
                })
            }
            Self::NotVisible(_) => Refusal::failed(self.to_string()),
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

const SELECTION_READBACK_TIMEOUT: Duration = Duration::from_millis(500);
const SELECTION_READBACK_POLL: Duration = Duration::from_millis(25);
const SELECTION_READBACK_STABILITY: Duration = Duration::from_millis(250);
/// How long a delivered click may take to show a selection that holds.
const SELECTION_CLICK_TIMEOUT: Duration = Duration::from_millis(950);
/// How long a menu-opening press waits for its menu to reach the AX tree.
const MENU_OPEN_TIMEOUT: Duration = Duration::from_millis(1000);
/// The longest one AX read of the menu wait may block an unresponsive app.
const MENU_READ_TIMEOUT: Duration = Duration::from_millis(100);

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
unsafe fn menu_beside(element: AXUIElementRef, deadline: Instant) -> bool {
    use crate::ax::bindings::AXUIElementSetMessagingTimeout;
    let left = || deadline.saturating_duration_since(Instant::now());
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
    timeout: Duration,
    poll: Duration,
) -> Option<ErroringPressWindowOutcome> {
    if open_before_press.is_empty() {
        return None;
    }
    desktop().poll(Instant::now() + timeout, poll, || {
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
    timeout: Duration,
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
        Duration::from_millis(800),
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
    timeout: Duration,
    stability: Duration,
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
        input: Input<Self, Click>,
    ) -> Result<DeliveryOutcome, Refusal> {
        let mut log = ClickLog::new();
        let (pid, window_id) = (input.pid, input.window_id);
        let clicked = self.click_target(input, &mut log).await;
        log.write(pid, window_id, clicked.is_ok());
        clicked
    }

    async fn click_target(
        &self,
        input: Input<Self, Click>,
        log: &mut ClickLog,
    ) -> Result<DeliveryOutcome, Refusal> {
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
        if desktop {
            log.kind = "desktop";
            let point = point.expect("desktop click requires a point");
            return self
                .desktop_click(&call, point, &button, count, modifiers, log)
                .await;
        }

        let pid = pid as i32;
        let cursor_key = super::cursor_tools::resolve_cursor_key(&call);
        let (element_index, window_id, element_guard) = resolved.into_parts(window_id);
        let window_id = super::native_window_id(window_id)?;
        if element_guard.is_none() {
            validate_click_action(&action, None)
                .map_err(|error| Refusal::failed(format!("click: {error}")))?;
        }
        let delivery_mode = call.delivery;
        let foreground = delivery_mode.is_foreground();

        // PID-routed key transitions can look correct for one AX poll and then
        // collapse to a plain click once AppKit resolves the gesture. Refuse
        // that false-success path. The explicit foreground rung uses physical
        // HID modifier transitions under an exact-window activation guard.
        if !modifiers.is_empty() && (!foreground || window_id.is_none()) {
            return Err(Refusal::other(
                "background_unavailable",
                "click modifiers require delivery_mode:\"foreground\" and window_id on macOS; \
                 background PID-routed events cannot preserve live modifier-key state",
                json!({
                    "effect": "refused",
                    "escalation": {
                        "recommended": "foreground",
                        "reason": "macOS modifier clicks require exact-window HID delivery so the target observes live modifier state"
                    }
                }),
            ));
        }

        let prompt = call.prompt;
        if let (Some(idx), Some(wid), Some(element)) = (element_index, window_id, element_guard) {
            let click = ElementClick {
                pid,
                wid,
                idx,
                element,
                mode: delivery_mode,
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
            log.kind = "element";
            let started = Instant::now();
            let clicked = spawn_blocking(move || click.run(&state))
                .await
                .unwrap_or_else(|error| Err(Refusal::task(error)));
            log.step("element", started);
            let (aim, origin, snapshot) = match clicked? {
                ElementClicked::Sent(sent) => return Ok(sent),
                ElementClicked::Link(aim, origin, snapshot) => (aim, origin, *snapshot),
            };
            log.kind = "element_pixel";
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
            return self.click_pixel(click, log).await;
        }

        let point = point.expect("a click has an element or a point");
        let started = Instant::now();
        let aimed = self
            .aim_at_pixel(&call, pid, window_id, point, debug_image_out)
            .await;
        log.step("aim", started);
        let (aim, snapshot) = aimed?;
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
        self.click_pixel(click, log).await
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
        log: &mut ClickLog,
    ) -> Result<DeliveryOutcome, Refusal> {
        let (x, y) = match call.capture_id.as_deref() {
            Some(capture_id) => {
                let bindings = &self.state.capture_bindings;
                bindings.admit_desktop_click(capture_id, call, shot_x, shot_y)?
            }
            None => super::desktop_screenshot_point(shot_x, shot_y),
        };
        let windows = super::desktop_pointer_guard::check("click", call, vec![(x, y)]).await?;
        let cursors = &self.state.cursor_registry;
        let cursor_key = super::cursor_tools::resolve_cursor_key(call);
        let draws = Dispatch::draw_cursor();
        if draws {
            cursors.aim(&cursor_key, x, y);
        }
        let started = Instant::now();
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
        log.step("deliver", started);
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
        Ok(DeliveryOutcome::untargeted(
            ActionTransport::MacosCgEventHid,
            format!(
                "✅ Sent screen-absolute {button_label} at desktop-pixel ({shot_x:.0},{shot_y:.0}) \
                 → screen-point ({x:.0},{y:.0}) (desktop scope; not driver-verified)."
            ),
        ))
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
    ) -> Result<(Aim, ActionWindowSnapshot), Refusal> {
        let invalid =
            |message: &'static str| Refusal::other("invalid_arguments", message, json!({}));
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
            let wid =
                window_id.ok_or_else(|| Refusal::failed("debug_image_out requires window_id."))?;
            // The resize the calling session sees in get_window_state.
            let max_dim = self
                .state
                .session_config
                .effective_max_image_dimension(call.session(), &self.state.config.read().unwrap());
            run_input("Not dispatching click: debug_image_out", move || {
                let png = crate::capture::screenshot_window_image(wid)?.into_png()?;
                let png = cua_driver_core::image_utils::resize_png_if_needed(&png, max_dim)?;
                cua_driver_core::image_utils::write_crosshair_png(&png, x, y, &path)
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
        let (frame, window) = super::px_frame::resolve_or_refuse_with_window(pid, wid).await?;
        snapshot.seed_window_description(window);
        if let Some(id) = capture_id {
            let bindings = &self.state.capture_bindings;
            (x, y) = bindings.admit_window_click(id, call, pid, wid, frame.native_size, (x, y))?;
        }
        let (screen, local) = frame.to_screen(x, y);
        if !call.delivery.is_foreground() {
            super::px_frame::refuse_outside("click", wid, local, &frame.bounds)?;
            let action = BackgroundAction::WindowPointer;
            super::gate_from_snapshot(&mut snapshot, pid, wid, None, action, false).await?;
        }
        Ok((Aim::in_window(wid, screen, local), snapshot))
    }

    /// Click a screen point of an admitted window. `x, y` clicks and token
    /// clicks on links without an `AXPress` share it, so both keep the user's
    /// focus, refuse covered points and report only what they can prove.
    async fn click_pixel(
        &self,
        req: PixelClickRequest,
        log: &mut ClickLog,
    ) -> Result<DeliveryOutcome, Refusal> {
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
        let pinned_window = if let Some(wid) = window_id.filter(|_| draws) {
            OVERLAY.send(&cursor_key, OverlayCommand::PinAbove(wid.into()));
            Some(wid)
        } else {
            None
        };

        let mut under_point = None;
        if let Some(wid) = background_wid {
            let started = Instant::now();
            let context = button == "right";
            let checked = refuse_menu_at(&mut snapshot, pid, wid, (x, y), context).await;
            log.step("menu_check", started);
            under_point = checked?;
        }
        if draws {
            cursors.aim(&cursor_key, x, y);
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
            let started = Instant::now();
            let focus_only = action == "focus";
            let pressed =
                press_under_point(&mut snapshot, pid, wid, (x, y), focus_only, under_point).await;
            log.step("hit_test", started);
            match pressed {
                Ok(sent) => {
                    if draws {
                        cursors.click(&cursor_key, x, y);
                    }
                    return Ok(sent);
                }
                Err(failed) if focus_only => {
                    let reason = match failed {
                        Some(failed) => format!("Background PX focus failed: {}", failed.error),
                        None => "Background PX focus is unavailable at the requested point".into(),
                    };
                    return Err(Refusal::other(
                        "background_unavailable",
                        format!(
                            "{reason}. Use the field's element_token from get_window_state, or \
                             delivery_mode:\"foreground\" if the user allows it."
                        ),
                        json!({}),
                    ));
                }
                Err(failed) => before_press = failed.map(|failed| failed.prior_front),
            }
        }

        // The AX hit-test above presses a popup's own element when AX puts
        // it in this window (Chrome's omnibox rows). A routed event cannot.
        let started = Instant::now();
        if let Some(wid) = background_wid {
            snapshot.invalidate_on_screen_if_epoch_changed();
            let windows = std::mem::take(snapshot.on_screen_mut());
            let checked =
                super::refuse_point_under_own_popup_with_windows(pid, wid, x, y, windows).await;
            match checked {
                Ok(windows) => *snapshot.on_screen_mut() = windows,
                Err(refusal) => {
                    log.step("popup_and_route", started);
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
        log.step("popup_and_route", started);
        let route = resolved_route?;
        let activation_policy = pixel_activation_policy(&button, fg, window_id.is_some(), route);

        // A pixel click can land on a "Sign In" button that opens a sheet or a
        // Safari link that activates a new tab, so it is watched as an AX press is.
        // Run `prior_front()` and `WindowChangeDetector::snapshot_*` off the
        // Tokio async worker because both can issue synchronous WindowServer IPCs.
        let started = Instant::now();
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
        log.step("prefocus", started);
        let (mut snapshot, current_front, known_front, prior_front, watch) =
            prefocus_result.map_err(Refusal::task)?;

        // A raw click can open a menu (a popup drawn without AX, a canvas
        // context menu); keep the user's key focus if it does.
        let started = Instant::now();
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
                        log.step("focus_enter", started);
                        restore_focus(None, key_focus).await;
                        return Err(refusal);
                    }
                };
            }
        }
        log.step("focus_enter", started);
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
        let started = Instant::now();
        let result = KEY_FOCUS
            .suppressed_with_front(
                (activation_policy == PixelActivationPolicy::SuppressTarget).then_some(pid),
                prior_front,
                suppress_known_front,
                "click.pixel",
                stack,
                || spawn_blocking(move || post.deliver()),
            )
            .await;
        log.step("deliver", started);

        apps::invalidate_frontmost_pid_cache();
        let started = Instant::now();
        restore_focus(focus, key_focus).await;
        log.step("focus_restore", started);
        let started = Instant::now();
        let changes = watch.detect_async().await;
        log.step("watch_detect", started);
        apps::invalidate_frontmost_pid_cache();

        let result = result.map_err(Refusal::task)?;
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
        let message =
            format_pixel_click_message(button_label, &target, origin_label.as_deref(), route);
        let transport = super::event_transport(delivery_mode);
        Ok(changes.after(DeliveryOutcome::sent(transport, delivery_mode, message)))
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
) -> Refusal {
    let foreground = route == PixelClickRoute::ForegroundHid;
    click_refusal(pid, wid, foreground, error).unwrap_or_else(|| {
        if foreground {
            super::pixel_route::foreground_unavailable(button_label, wid, &error.to_string())
        } else {
            Refusal::failed(format!("{button_label} failed: {error}"))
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
) -> Result<Option<Option<Ax>>, Refusal> {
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
) -> Result<DeliveryOutcome, Option<FailedPress>> {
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
    snapshot.invalidate_after_mutation();
    let error = match pressed {
        Ok(Some(press)) => return Ok(hit_test_press(press, focus_only, &changes)),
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
            let pressed_at = Instant::now();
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

/// Report a completed background PX hit-test AX action, with the window and
/// foreground changes it made, as the element-token AX path does.
fn hit_test_press(outcome: HitTestPress, focus_only: bool, changes: &Changes) -> DeliveryOutcome {
    let (summary, suspicion) = match outcome {
        HitTestPress::Acted => {
            let label = if focus_only { "focused" } else { "pressed" };
            (
                format!("✅ PX hit-test {label} the background element via AX."),
                None,
            )
        }
        HitTestPress::WebPopupItem { role, unchanged } => (
            format!(
                "PX hit-test pressed the {role} under the point via AX: it is an \
                 item of an open web popup, which a background pointer click \
                 would close without choosing."
            ),
            unchanged.then_some(NoopSuspicion::BackgroundWebUnchanged),
        ),
    };
    let transport = ActionTransport::MacosAxAction;
    let sent = DeliveryOutcome::sent(transport, ActualDelivery::Background, summary);
    ax_click_outcome(sent, false, suspicion, changes)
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
    mode: super::DeliveryMode,
    count: usize,
    prompt: PromptInput,
    modifiers: Vec<String>,
    cursor_key: String,
}

/// What a click on an element came to.
enum ElementClicked {
    Sent(DeliveryOutcome),
    /// A link that has no AXPress: its live point, for the pixel path, with
    /// what was read about the window on the way.
    Link(Aim, PixelElementOrigin, Box<ActionWindowSnapshot>),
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
    fn run(mut self, state: &ToolState) -> Result<ElementClicked, Refusal> {
        let (pid, wid, idx) = (self.pid, self.wid, self.idx);
        let foreground = self.mode.is_foreground();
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
                .map_err(Refusal::from)
        };
        let mut gate = if foreground {
            None
        } else {
            Some(decide_window(wid, gate_action)?)
        };
        let center = target
            .frame
            .and_then(crate::ax::bindings::finite_screen_center);
        validate_click_action(&self.action, Some(&target.actions))
            .map_err(|error| Refusal::failed(format!("click: {error}")))?;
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
        let in_web_content = (foreground || route_link_to_pixel)
            && ensure_sheet_target(&self.element)
                .map_err(|_| StaleTarget::SheetBlocked.refusal())?
                .web_window
                .is_some();
        let mut windows = crate::windows::OnScreenWindows::default();
        if !foreground && matches!(self.action.as_str(), "press" | "show_menu") {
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
            if center.is_some() && !foreground && !covered {
                let decided = decide_window(target_wid, BackgroundAction::WindowPointer)?;
                if decided.retried {
                    windows.clear();
                }
                gate = Some(decided);
            }
            if center.is_some()
                && (!foreground || apps::frontmost_pid() == Some(pid))
                && (crate::ax::actions::has_any(&target.actions) || in_web_content)
            {
                ensure_enabled(pid, ptr, "AXPress", false)
                    .map_err(|error| self.error(error, "AX action"))?;
            }
            Dispatch::current()
                .check()
                .map_err(|error| self.error(error, "AX action"))?;
            let aim = unsafe { resolve_live_link_point(element, &label, target_wid, center) }
                .map_err(|refusal| refusal.refusal())?;
            let mut snapshot = ActionWindowSnapshot::default();
            if let Some(gate) = gate {
                if let Some(window) = gate.window {
                    snapshot.seed_window_description(window);
                }
                snapshot.seed_focused_window(gate.focused_window, gate.gate_epoch);
            }
            snapshot.seed_on_screen(windows);
            let element = self.element;
            let origin = PixelElementOrigin { element, label };
            return Ok(ElementClicked::Link(aim, origin, Box::new(snapshot)));
        }
        if pointer.is_some() && foreground && apps::frontmost_pid() == Some(pid) {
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
                return Err(Refusal::failed(
                    "Cannot resolve the element centre for a pointer click. Pass x and y directly.",
                ));
            };
            let bounds = gate
                .and_then(|gate| gate.window)
                .map(|window| window.bounds);
            let route = self
                .pointer_click(center, bounds)
                .map_err(|error| self.error(error, gesture))?;
            let cursors = &state.cursor_registry;
            cursors.click(&self.cursor_key, center.0, center.1);
            return Ok(ElementClicked::Sent(DeliveryOutcome::sent(
                super::event_transport(self.mode),
                self.mode,
                format!(
                    "✅ Posted {gesture} to pid {pid} at element [{idx}] center \
                     ({route}; not driver-verified — confirm via screenshot)."
                ),
            )));
        }

        let window_verified_open_at = gate
            .filter(|gate| gate.window.is_some())
            .map(|gate| gate.gate_windows_epoch);
        self.press(target, windows, window_verified_open_at)
            .map(ElementClicked::Sent)
    }

    /// Perform the AX action and report what it changed.
    fn press(
        &self,
        target: ClickTarget<'_>,
        mut windows: crate::windows::OnScreenWindows,
        window_verified_open_at: Option<u64>,
    ) -> Result<DeliveryOutcome, Refusal> {
        let prior = KEY_FOCUS.prior();
        let foreground = self.mode.is_foreground();
        let snapshot = if foreground {
            WindowChangeDetector::snapshot_without_suppression(prior)
        } else {
            WindowChangeDetector::snapshot_with_windows(prior, &mut windows)
        };
        let guard = (!foreground).then(|| {
            let stack = windows.as_deref().map(stacked);
            KEY_FOCUS.guard(self.pid, prior, "click.AXPress", stack.as_ref())
        });
        drop(windows);
        let result = self
            .dispatch(target, prior, window_verified_open_at)
            .map(|outcome| {
                let suspicion = outcome.noop_suspicion();
                (outcome, suspicion)
            });
        if let Some(guard) = guard {
            guard.finish();
        }
        apps::invalidate_frontmost_pid_cache();
        let acted_at = Instant::now();
        let changes = snapshot.detect();
        apps::invalidate_frontmost_pid_cache();
        let (outcome, suspicion) = result.map_err(|error| self.error(error, "AX action"))?;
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
        let transport = if outcome.via_pixel {
            super::event_transport(self.mode)
        } else {
            ActionTransport::MacosAxAction
        };
        let sent = DeliveryOutcome::sent(transport, self.mode, outcome.summary);
        Ok(ax_click_outcome(
            sent,
            outcome.verified,
            suspicion,
            &changes,
        ))
    }

    fn error(&self, error: anyhow::Error, action: &str) -> Refusal {
        click_refusal(self.pid, self.wid, self.mode.is_foreground(), &error)
            .unwrap_or_else(|| Refusal::failed(format!("{action} failed: {error}")))
    }

    /// Click the element's centre and name the route taken, which proves
    /// neither focus nor effect. `known_bounds` is its window's frame, when
    /// already read.
    fn pointer_click(
        &self,
        center: (f64, f64),
        known_bounds: Option<crate::windows::WindowBounds>,
    ) -> anyhow::Result<&'static str> {
        const BACKGROUND: &str = "background CGEvent";
        let (pid, wid, prompt) = (self.pid, self.wid, self.prompt);
        let foreground = self.mode.is_foreground();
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
            return routed_click().map(|()| BACKGROUND);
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
            return Ok("foreground HID");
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
            "CGEvent with foreground assist; activation not verified"
        } else {
            BACKGROUND
        })
    }

    fn dispatch(
        &self,
        target: ClickTarget<'_>,
        prior: Option<i32>,
        window_verified_open_at: Option<u64>,
    ) -> anyhow::Result<AxClickOutcome> {
        Dispatch::current().check()?;
        if !self.mode.is_foreground() {
            let target = if target.epoch == desktop().snapshot().epoch {
                target
            } else {
                self.element
                    .click_target()
                    .ok_or(StaleTarget::IdentityChanged)?
            };
            return perform_ax_click(self, target, prior, window_verified_open_at);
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
        if self.modifiers.is_empty() {
            crate::input::skylight::with_foreground_assist_prepared(
                self.pid, self.wid, prepare, action,
            )?;
        } else {
            crate::input::skylight::with_foreground_hid_activation_prepared(
                self.pid, self.wid, prepare, action,
            )?;
        }
        outcome.ok_or_else(|| anyhow::anyhow!("foreground AX click did not execute"))
    }

    /// A pixel route needs fresh capture geometry and stricter admission.
    /// Never run either on the advertised AXPress path.
    fn pixel_target(&self, center: (f64, f64)) -> Option<Aim> {
        let frame = super::px_frame::resolve_window_px_frame(self.wid).ok()?;
        if !self.mode.is_foreground() {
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
    page: Option<(crate::ax::web_effect::PageProbe, Instant)>,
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
    let settle = Duration::from_millis(80);
    Ok(crate::input::skylight::activate_without_raise_settled(pid, click.wid, settle).is_some())
}

/// Quiet time after an `AXPress` before the driver asks a web field for focus.
/// An `AXFocused` write made while WebKit is still handling the press fails
/// or is dropped, so the first request waits this long.
const FOCUS_REQUEST_GRACE: Duration = Duration::from_millis(40);
/// Gap between focus requests when the field still does not report focus.
const FOCUS_REQUEST_RETRY: Duration = Duration::from_millis(60);
/// How many times the driver asks a web field for focus before giving up.
const FOCUS_REQUEST_ATTEMPTS: u32 = 4;
/// The least time an enabled settle wait may have left, so the focus requests
/// above still run when the window watch already used the configured cap.
const FOCUS_REQUEST_FLOOR: Duration = Duration::from_millis(250);

/// Whether the next `AXFocused` request is due. `elapsed` is the time since the
/// press, `last_attempt` the elapsed time of the previous request. Pure.
fn focus_request_due(elapsed: Duration, attempts: u32, last_attempt: Option<Duration>) -> bool {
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
fn wait_for_web_focus(pid: i32, element: &RetainedElement, cap: Duration) {
    let cap = cap.max(FOCUS_REQUEST_FLOOR);
    let el = element.as_ptr() as AXUIElementRef;
    let start = Instant::now();
    let mut attempts = 0u32;
    let mut last_attempt = None;
    AxWait::arm(pid, &[AxSignal::FocusedElement]).until_held(cap, Duration::from_millis(8), || {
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
    });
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
    let delivery = PidClick::routed(click.mode.is_foreground());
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
    let delivery = PidClick::routed(click.mode.is_foreground());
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
    if click.mode.is_foreground() && modified {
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
        let delivery = PidClick::routed(click.mode.is_foreground());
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
    let primed = !click.mode.is_foreground()
        && prime_key_window_for_background_press(click, ax_action, prior)?;
    let host = ensure_sheet_target(&click.element)?;
    let probe = watch_page && !click.mode.is_foreground() && press && host.web_window.is_some();
    // The windows this press can close: the addressed one and, when that is
    // only the parent, the sheet the element is in (#10318).
    let own_sheet = host.sheet_window_id().filter(|own| *own != window_id);
    let page = host
        .web_window
        .filter(|_| probe)
        .and_then(|window| crate::ax::web_effect::PageProbe::before_press(pid, role, window));
    // A control that already shows a menu gives the wait nothing to see.
    let menu_wait = watch_page && opens_menu(ax_action, role) && {
        let deadline = Instant::now() + MENU_OPEN_TIMEOUT;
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
    let pressed_at = Instant::now();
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
        let deadline = Instant::now() + MENU_OPEN_TIMEOUT;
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

/// Say what a dispatched AX click did and what it changed. AXPerformAction
/// returning success does not confirm the on-screen effect, so without a
/// read-back the click is unverifiable, or a suspected no-op when the driver
/// has evidence the press did nothing (see [`NoopSuspicion`]) and it opened no
/// window. The escalation names the rung that reaches the control.
///
/// A window the previous action's detached tail saw says nothing about this
/// press, so only `changes.new_windows` lifts a suspected no-op.
fn ax_click_outcome(
    mut sent: DeliveryOutcome,
    verified: bool,
    suspicion: Option<NoopSuspicion>,
    changes: &Changes,
) -> DeliveryOutcome {
    if verified {
        sent = sent.verified(EvidenceKind::AccessibilityReadback, "");
    } else if let Some(suspicion) = suspicion.filter(|_| changes.new_windows.is_empty()) {
        let (kind, reason) = match suspicion {
            NoopSuspicion::UnadvertisedAction => (
                EscalationKind::RetryWithPixelTarget,
                "element does not advertise this action — the AX press likely no-op'd. Do an \
                 element px action: click by pixel (x,y) off the screenshot from \
                 get_window_state.",
            ),
            NoopSuspicion::BackgroundWebUnchanged => {
                sent.summary.push_str(BACKGROUND_WEB_NOOP_NOTE);
                (
                    EscalationKind::RetryWithForegroundDelivery,
                    "the page did not change within the settle window after the background press; \
                     controls that act only for a focused page ignore it. Check the window first: \
                     a press with no visible effect (a copy, a slow request) can still have acted. \
                     If it did not, retry with delivery_mode:\"foreground\" if the user allows the \
                     window to come forward.",
                )
            }
        };
        sent = sent
            .effect(ActionEffect::SuspectedNoop)
            .escalate(kind, reason);
    }
    changes.after(sent)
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
#[path = "click_tests.rs"]
mod tests;

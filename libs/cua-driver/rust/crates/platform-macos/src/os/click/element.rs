// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A click on an element from a snapshot. It performs the accessibility
//! action, which the app takes without coming to the front, and proves what it
//! can by reading back:
//!
//! - A text input of a web page: wait until the page moved its focus there
//!   (event driven, capped by `CUA_DRIVER_WEBKIT_SETTLE_MS`).
//! - A control that opens a menu: wait up to 1 s until the menu is in the
//!   tree, so that the next snapshot has it.
//! - An element that does not advertise a press: select what is around it, put
//!   the caret into it, or click it, whichever it can take.

use super::link::{
    link_label, pixel_target_window_id, resolve_live_link_point, should_route_link_click_to_pixel,
    LinkPointRefusal, PixelElementOrigin,
};
use crate::{
    apps,
    ax::{
        bindings::{
            ancestry, copy_bool_attr, copy_children, copy_element_attr, copy_string_attr,
            element_at_screen_position, finite_screen_center, is_self_or_ancestor, kAXErrorSuccess,
            perform_action, AXError, AXUIElementRef, Ax,
        },
        exact_target::{sheet_target, Host, SheetTarget},
        snapshot::{ClickTarget, RetainedElement},
    },
    events::{AxSignal, AxWait},
    input::{
        mouse::{button_named, click_desktop, click_pid, Aim, PidClick},
        skylight::{ForegroundHold, ForegroundTarget},
    },
    key_focus_guard::{stacked, KEY_FOCUS},
    os::{
        gate::{self, Asked},
        menu,
        native::event_transport,
        px_frame,
        refuse::{element_disabled, input_refusal},
        text,
    },
    window_change_detector::{Changes, WindowChangeDetector},
    windows::{ActionWindowSnapshot, OnScreenWindows, WindowBounds, WindowDescription},
};
use cua_driver_core::{
    action_record::{ActionEffect, ActionTransport, ActualDelivery, EscalationKind, EvidenceKind},
    background_input::BackgroundAction,
    delivery::DeliveryMode,
    desktop_state::{desktop, Dispatch},
    interactive_input::PointerButton,
    os_backend::{
        with_foreground, BadArgument, DeliveryOutcome, InputFault, Note, Refusal, Unreachable,
    },
    security_prompt::PromptInput,
};
use cursor_overlay::{CursorRegistry, OverlayCommand, OVERLAY};
use std::time::{Duration, Instant};

/// Why an element can no longer take the click it was observed for.
#[derive(Debug)]
pub(super) enum StaleTarget {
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
        let why = match self {
            Self::SheetBlocked => Unreachable::BehindSheet,
            Self::IdentityChanged => Unreachable::Changed,
        };
        InputFault::Element { tool: "click", why }.into()
    }
}

/// Check modal coverage and keep what holds the element from the same AX walk.
pub(super) fn ensure_sheet_target(element: &RetainedElement) -> anyhow::Result<Host<Ax>> {
    match element.ax().and_then(sheet_target) {
        Some(SheetTarget::Clear(host)) => Ok(host),
        Some(SheetTarget::Blocked) | None => anyhow::bail!(StaleTarget::SheetBlocked),
    }
}

pub(super) fn ensure_observed_identity(element: &RetainedElement) -> anyhow::Result<()> {
    if !element.observed_identity_is_current() {
        anyhow::bail!(StaleTarget::IdentityChanged);
    }
    Ok(())
}

/// The refusal behind a click that sent nothing, or `None` for a plain failure.
pub(super) fn click_refusal(
    pid: i32,
    wid: u32,
    foreground: bool,
    error: &anyhow::Error,
) -> Option<Refusal> {
    if let Some(stale) = error.downcast_ref::<StaleTarget>() {
        return Some(stale.refusal());
    }
    if let Some(refusal) = error.downcast_ref::<LinkPointRefusal>() {
        return Some(refusal.refusal());
    }
    element_disabled("click", (pid, wid), error, foreground).or_else(|| input_refusal(error))
}

/// Rewrite a right-button token press (including aliases like `click` and
/// `AXPress`) to `show_menu` so it never dispatches as a left press or routes
/// to a left pixel click.
pub(super) fn resolve_element_click_action(button: &str, action: String) -> String {
    if button == "right" && crate::input::ax_actions::map_action(&action).ok() == Some("AXPress") {
        "show_menu".into()
    } else {
        action
    }
}

/// Roles whose click means "put the caret here" rather than "activate". AppKit
/// advertises no `AXPress` on any of them.
pub(super) fn is_text_entry_role(role: &str) -> bool {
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

pub(super) fn selection_readback_confirms(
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

pub(super) const SELECTION_READBACK_TIMEOUT: Duration = Duration::from_millis(500);

pub(super) const SELECTION_READBACK_POLL: Duration = Duration::from_millis(25);

pub(super) const SELECTION_READBACK_STABILITY: Duration = Duration::from_millis(250);

/// How long a delivered click may take to show a selection that holds.
pub(super) const SELECTION_CLICK_TIMEOUT: Duration = Duration::from_millis(950);

/// How long a menu-opening press waits for its menu to reach the AX tree.
pub(super) const MENU_OPEN_TIMEOUT: Duration = Duration::from_millis(1000);

/// The longest one AX read of the menu wait may block an unresponsive app.
pub(super) const MENU_READ_TIMEOUT: Duration = Duration::from_millis(100);

/// Whether `ax_action` on `role` opens a menu that belongs to the element: a
/// SwiftUI `Menu` (AXMenuButton) or an AppKit popup button publishes it beside
/// or under the control. A menu bar item keeps its menu in the tree while
/// closed, and a context menu (AXShowMenu on any other role) belongs to no
/// element, so neither is waited for.
pub(super) fn opens_menu(ax_action: &str, role: &str) -> bool {
    matches!(ax_action, "AXPress" | "AXShowMenu")
        && matches!(role, "AXMenuButton" | "AXPopUpButton")
}

/// Whether an AXMenu holding at least one item is among `element`'s children
/// or its siblings. SwiftUI publishes a `Menu`'s open menu in both places;
/// AppKit puts it under the popup button or menu bar item. Each read is
/// capped at `MENU_READ_TIMEOUT` and none starts after `deadline`, so an app
/// that stops answering cannot hold the caller past it.
pub(super) unsafe fn menu_beside(element: AXUIElementRef, deadline: Instant) -> bool {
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
pub(super) fn is_toggle_press(ax_action: &str, role: &str, advertised: &[String]) -> bool {
    ax_action == "AXPress"
        && matches!(role, "AXRadioButton" | "AXCheckBox")
        && advertised.iter().any(|action| action == "AXPress")
}

/// AX errors that AppKit apps return from a press they performed (#3835).
/// Errors that mean the request never reached the app (illegal argument,
/// invalid element, API disabled) are not among them. Cannot complete is not
/// either: alone it proves nothing, so only
/// [`press_error_may_have_opened_sheet`] accepts it, and only with a sheet
/// that opened after the press.
pub(super) fn press_error_may_have_acted(err: AXError) -> bool {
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
pub(super) fn press_error_may_have_opened_sheet(err: AXError) -> bool {
    press_error_may_have_acted(err) || err == crate::ax::bindings::kAXErrorCannotComplete
}

/// Window-level lifecycle transition observed after an erroring AX press that
/// proves the press reached the app and changed modal state (#8432).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ErroringPressWindowOutcome {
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
pub(super) fn window_closed(window_id: u32) -> bool {
    crate::windows::describe_window(window_id).is_none()
}

/// Whether an erroring press closed one of the element's windows or, before
/// `timeout`, opened an attached modal sheet over the target. A window that was
/// already gone when the press ran (closed between the snapshot and the press)
/// did not transition because of the press, so a dead element's error is not
/// polled or reported as landed.
pub(super) fn press_window_outcome(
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
pub(super) fn toggle_press_shows(role: &str, before: &str, now: &str) -> bool {
    now != before && (role != "AXRadioButton" || now == "1")
}

/// Finder's AXOpen on a folder icon navigates the window, destroying the icon,
/// and returns -25205 although it ran. Count that error only when, before
/// `timeout`, the element no longer exists and the window title moved away
/// from `before`; return the new title. `wait` was armed for titles before the
/// action.
pub(super) fn replaced_element_title(
    wait: &AxWait,
    err: AXError,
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
pub(super) unsafe fn window_before_open(element: AXUIElementRef) -> Option<(Ax, String)> {
    let window = copy_element_attr(element, "AXWindow")?;
    // Short reads, here and in the wait after the action.
    window.set_timeout(0.1);
    let title = copy_string_attr(*window, "AXTitle")?;
    Some((window, title))
}

/// After AXOpen on `element` returned `err`: the window's new title when the
/// open replaced its own element (see `replaced_element_title`).
pub(super) unsafe fn replaced_by_open(
    wait: &AxWait,
    element: AXUIElementRef,
    err: AXError,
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
pub(super) fn settled_value(
    wait: &AxWait,
    shows: impl Fn(&str) -> bool,
    mut read: impl FnMut() -> Option<String>,
    timeout: Duration,
    stability: Duration,
) -> Option<String> {
    let settled = wait.until_settled(timeout, stability, || read().filter(|now| shows(now)))?;
    (read().as_deref() == Some(settled.as_str())).then_some(settled)
}

/// Why the driver suspects an AX press did nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NoopSuspicion {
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
pub(super) struct ElementClick {
    pub(super) pid: i32,
    pub(super) wid: u32,
    pub(super) idx: usize,
    pub(super) element: RetainedElement,
    pub(super) action: String,
    pub(super) button: String,
    pub(super) mode: DeliveryMode,
    pub(super) count: usize,
    pub(super) prompt: PromptInput,
    pub(super) modifiers: Vec<String>,
    pub(super) cursor_key: String,
}

/// What the checks of an element click left to do.
pub(super) enum Admitted {
    Element(Box<AdmittedClick>),
    /// A link that has no AXPress: its live point, for the pixel path, with
    /// what was read about the window on the way.
    Link(Box<(Aim, PixelElementOrigin, ActionWindowSnapshot)>),
}

/// An element click that may be sent, with what its checks read.
pub(super) struct AdmittedClick {
    click: ElementClick,
    target: ClickTarget,
    /// The element takes a pointer click at its centre instead of an action.
    by_pointer: bool,
    windows: OnScreenWindows,
    /// The window as the gate read it, and the epoch of that read. Kept only
    /// when the gate read once.
    window: Option<(WindowDescription, u64)>,
}

/// Refuse a disabled element. The activation settles first when the click just
/// fronted its window.
pub(super) fn ensure_enabled(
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

/// Whether the gesture has no accessibility action on an element with
/// `actions`, so that the pointer has to make it.
pub(super) fn needs_pointer(button: &str, count: usize, actions: &[String]) -> bool {
    match (button, count) {
        ("middle", _) | ("left", 3) => true,
        ("left", 2) => !actions.iter().any(|action| action == "AXOpen"),
        _ => false,
    }
}

impl ElementClick {
    /// Prove the element, pick one actuator for it, and admit that. Blocks.
    pub(super) fn admit(mut self) -> Result<Admitted, Refusal> {
        let (pid, wid, idx) = (self.pid, self.wid, self.idx);
        let foreground = self.mode.is_foreground();
        let ptr = self.element.as_ptr();
        let element = ptr as AXUIElementRef;
        let Some(target) = self.element.click_target() else {
            return Err(StaleTarget::IdentityChanged.refusal());
        };
        // A failed AXOpen never retries through a differently gated pointer.
        let by_pointer = needs_pointer(&self.button, self.count, &target.actions);
        if self.count == 2 && !by_pointer {
            self.action = "open".into();
        }
        let gate_action = if by_pointer {
            BackgroundAction::WindowPointer
        } else {
            BackgroundAction::AxSemantic
        };
        let decide_window =
            |window_id, action| Asked::new(pid, window_id, action).decide(Some(ptr), None);
        let mut gate = if foreground {
            None
        } else {
            Some(decide_window(wid, gate_action)?)
        };
        let center = target
            .frame
            .and_then(crate::ax::bindings::finite_screen_center);
        validate_click_action(&self.action, Some(&target.actions)).map_err(|error| {
            BadArgument::ElementAction {
                index: idx,
                action: self.action.clone(),
                why: error.to_string(),
            }
        })?;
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
        let mut windows = OnScreenWindows::default();
        if !foreground && matches!(self.action.as_str(), "press" | "show_menu") {
            let mut waited = false;
            if let Some(refusal) = menu::raise::background_menu_refusal(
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
            let label = link_label(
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
                snapshot.seed_focused_window(gate.focused_window, gate.epoch);
            }
            snapshot.seed_on_screen(windows);
            let element = self.element;
            let origin = PixelElementOrigin {
                element,
                role: identity.role,
                title: identity.title.or(identity.description).unwrap_or_default(),
                label,
            };
            return Ok(Admitted::Link(Box::new((aim, origin, snapshot))));
        }
        if by_pointer && foreground && apps::frontmost_pid() == Some(pid) {
            // Only a refusal ends the click here: activation can enable the
            // control, and delivery checks again.
            let refusal = ensure_enabled(pid, ptr, "click", false)
                .err()
                .and_then(|error| click_refusal(pid, wid, true, &error));
            if let Some(refusal) = refusal {
                return Err(refusal);
            }
        }

        // What the gate read is reused only when it was read at once.
        let window = gate
            .filter(|gate| !gate.retried)
            .and_then(|gate| Some((gate.window?, gate.windows_epoch)));
        Ok(Admitted::Element(Box::new(AdmittedClick {
            click: self,
            target,
            by_pointer,
            windows,
            window,
        })))
    }

    /// Input on its way to the element through accessibility.
    fn performed(&self, action: &str) -> DeliveryOutcome {
        DeliveryOutcome::sent(ActionTransport::MacosAxAction, self.mode).by(action)
    }

    /// A pointer click on its way to the screen point.
    fn clicked(&self, (x, y): (f64, f64)) -> DeliveryOutcome {
        DeliveryOutcome::sent(event_transport(self.mode), self.mode).at(x, y)
    }

    /// Perform the AX action and report what it changed.
    fn press(
        &self,
        target: ClickTarget,
        mut windows: OnScreenWindows,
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
        let (role, title) = (target.identity.role.clone(), target.identity.title.clone());
        let result = self
            .dispatch(target, prior, window_verified_open_at)
            .map(|clicked| {
                let suspicion = clicked.noop_suspicion();
                (clicked, suspicion)
            });
        if let Some(guard) = guard {
            guard.finish();
        }
        apps::invalidate_frontmost_pid_cache();
        let acted_at = Instant::now();
        let changes = snapshot.detect();
        apps::invalidate_frontmost_pid_cache();
        let (clicked, suspicion) = result.map_err(|error| self.error(error, "AX action"))?;
        // For text inputs in web content, wait for the page to move
        // DOM focus onto the field. The wait ends as soon as AX
        // reports the field focused and stable, and is capped by
        // `CUA_DRIVER_WEBKIT_SETTLE_MS` (default 800, the old fixed
        // wait). The window watch above already used part of it.
        if clicked.needs_webkit_delay {
            let total = cua_driver_core::pacing::webkit_settle_cap();
            if !total.is_zero() {
                wait_for_web_focus(
                    self.pid,
                    &self.element,
                    total.saturating_sub(acted_at.elapsed()),
                );
            }
        }
        let sent = clicked.sent.on(role, title.unwrap_or_default());
        Ok(ax_click_outcome(sent, suspicion, &changes))
    }

    fn error(&self, error: anyhow::Error, action: &str) -> Refusal {
        click_refusal(self.pid, self.wid, self.mode.is_foreground(), &error)
            .unwrap_or_else(|| Refusal::failed(format!("{action} failed: {error}")))
    }

    /// Click the element's centre, which proves neither focus nor effect.
    /// `known_bounds` is its window's frame, when already read.
    fn pointer_click(
        &self,
        center: (f64, f64),
        known_bounds: Option<WindowBounds>,
    ) -> anyhow::Result<DeliveryOutcome> {
        let (pid, wid) = (self.pid, self.wid);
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
            return routed_click().map(|()| self.clicked(center));
        }
        // Held modifier keys need the real input queue.
        let hid = !self.modifiers.is_empty();
        with_foreground(
            || self.hold(hid),
            |hold| {
                prepare()?;
                if hid {
                    let modifiers: Vec<&str> = self.modifiers.iter().map(String::as_str).collect();
                    let prompt = self.prompt;
                    hold.send(|| {
                        let unchecked = || Ok(());
                        click_desktop(
                            prompt, center, button, self.count, &modifiers, true, &unchecked,
                        )
                    })?;
                } else {
                    hold.send(routed_click)?;
                }
                let mut sent = self.clicked(center);
                if !hold.assisted() {
                    sent.record.actual_delivery = Some(ActualDelivery::Background);
                }
                Ok(sent)
            },
        )
    }

    fn hold(&self, hid: bool) -> anyhow::Result<ForegroundHold> {
        ForegroundHold::acquire(ForegroundTarget {
            pid: self.pid,
            window: self.wid,
            hid,
            owner_verified: false,
        })
    }

    fn dispatch(
        &self,
        target: ClickTarget,
        prior: Option<i32>,
        window_verified_open_at: Option<u64>,
    ) -> anyhow::Result<Clicked> {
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
        with_foreground(
            || self.hold(!self.modifiers.is_empty()),
            |hold| {
                ensure_enabled(self.pid, self.element.as_ptr(), &self.action, true)?;
                // AXPerformAction is synchronous. The hold owns the
                // menu-aware, bounded handback to the previous window.
                hold.send(|| {
                    let refreshed = self
                        .element
                        .click_target()
                        .ok_or(StaleTarget::IdentityChanged)?;
                    perform_ax_click(self, refreshed, prior, None)
                })
            },
        )
    }

    /// A pixel route needs fresh capture geometry and stricter admission.
    /// Never run either on the advertised AXPress path.
    fn pixel_target(&self, center: (f64, f64)) -> Option<Aim> {
        let frame = px_frame::resolve_window_px_frame(self.wid).ok()?;
        if !self.mode.is_foreground() {
            let action = BackgroundAction::WindowPointer;
            let element = Some(self.element.as_ptr());
            Asked::new(self.pid, self.wid, action)
                .decide(element, None)
                .ok()?;
        }
        Dispatch::current().check().ok()?;
        ensure_observed_identity(&self.element).ok()?;
        ensure_sheet_target(&self.element).ok()?;
        Some(Aim::over(self.wid, center, &frame.bounds))
    }
}

impl AdmittedClick {
    /// The element's centre, when it has one.
    pub(super) fn center(&self) -> Option<(f64, f64)> {
        self.target.frame.and_then(finite_screen_center)
    }

    /// The element takes a pointer click at its centre instead of an action.
    pub(super) fn by_pointer(&self) -> bool {
        self.by_pointer
    }

    pub(super) fn window_id(&self) -> u32 {
        self.click.wid
    }

    /// Blocks until the element took the click.
    pub(super) fn send(self) -> Result<DeliveryOutcome, Refusal> {
        let center = self.center();
        let Self {
            click,
            target,
            by_pointer,
            windows,
            window,
        } = self;
        if !by_pointer {
            return click.press(target, windows, window.map(|(_, epoch)| epoch));
        }
        let Some(center) = center else {
            return Err(Refusal::failed(
                "Cannot resolve the element centre for a pointer click. Pass x and y directly.",
            ));
        };
        let sent = click
            .pointer_click(center, window.map(|(window, _)| window.bounds))
            .map_err(|error| click.error(error, "pointer click"))?;
        let identity = target.identity;
        Ok(sent.on(identity.role, identity.title.unwrap_or_default()))
    }
}

/// What a dispatched click did, as far as the driver can tell.
pub(super) struct Clicked {
    pub(super) sent: DeliveryOutcome,
    pub(super) needs_webkit_delay: bool,
    /// Set when the element did not advertise the action.
    pub(super) unadvertised: bool,
    /// The browser window of a background web press, read just before it, and
    /// when it was pressed.
    pub(super) page: Option<(crate::ax::web_effect::PageProbe, Instant)>,
}

impl From<DeliveryOutcome> for Clicked {
    fn from(sent: DeliveryOutcome) -> Self {
        Self {
            sent,
            needs_webkit_delay: false,
            unadvertised: false,
            page: None,
        }
    }
}

impl Clicked {
    /// Watch the page of a background web press (blocking), and name the
    /// suspected no-op, if any.
    pub(super) fn noop_suspicion(&self) -> Option<NoopSuspicion> {
        if self.sent.record.effect == ActionEffect::Confirmed {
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
pub(super) fn press_needs_key_window(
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
pub(super) fn prime_key_window_for_background_press(
    click: &ElementClick,
    action: &str,
    front: Option<i32>,
) -> anyhow::Result<bool> {
    let pid = click.pid;
    let native = || !text::is_browser_pid(pid) && !crate::browser::is_electron(pid);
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
pub(super) const FOCUS_REQUEST_GRACE: Duration = Duration::from_millis(40);

/// Gap between focus requests when the field still does not report focus.
pub(super) const FOCUS_REQUEST_RETRY: Duration = Duration::from_millis(60);

/// How many times the driver asks a web field for focus before giving up.
pub(super) const FOCUS_REQUEST_ATTEMPTS: u32 = 4;

/// The least time an enabled settle wait may have left, so the focus requests
/// above still run when the window watch already used the configured cap.
pub(super) const FOCUS_REQUEST_FLOOR: Duration = Duration::from_millis(250);

/// Whether the next `AXFocused` request is due. `elapsed` is the time since the
/// press, `last_attempt` the elapsed time of the previous request. Pure.
pub(super) fn focus_request_due(
    elapsed: Duration,
    attempts: u32,
    last_attempt: Option<Duration>,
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
pub(super) fn wait_for_web_focus(pid: i32, element: &RetainedElement, cap: Duration) {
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
pub(super) fn needs_web_focus_settle(
    ax_action: &str,
    role: &str,
    in_web_area: impl FnOnce() -> bool,
) -> bool {
    ax_action == "AXPress" && matches!(role, "AXTextField" | "AXTextArea") && in_web_area()
}

/// Whether `element` or an ancestor of it inside its window is a web area.
/// Bounded so a cyclic or very deep tree cannot stall the click.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef`.
pub(super) unsafe fn in_web_area(element: AXUIElementRef) -> bool {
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
pub(super) fn focus_text_entry(
    click: &ElementClick,
    role: &str,
    aim: impl FnOnce() -> Option<Aim>,
) -> anyhow::Result<Clicked> {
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
        return Ok(click
            .performed("AXFocused")
            .verified(
                EvidenceKind::AccessibilityReadback,
                "the field has the keyboard focus",
            )
            .into());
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
    let sent = click.clicked(aim.screen);
    Ok(if focused_by_pointer {
        sent.verified(
            EvidenceKind::AccessibilityReadback,
            "the field has the keyboard focus",
        )
    } else {
        sent.note(Note::FocusElsewhere {
            now: "another element".into(),
        })
    }
    .into())
}

/// Whether a gate already decided for `window_id` also covers a pointer event
/// there: it read the facts once, nothing changed since, and they allow it.
pub(super) fn gate_covers_pointer(
    gate: &gate::Admitted,
    pid: i32,
    window_id: u32,
    current_epoch: u64,
) -> bool {
    use cua_driver_core::background_input::{decide_background_input, ExactWindowTarget};
    let target = ExactWindowTarget {
        pid: pid as u32,
        window_id: window_id.into(),
    };
    !gate.retried
        && gate.epoch == current_epoch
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
pub(super) fn click_without_press(
    click: &ElementClick,
    role: &str,
    center: Option<(f64, f64)>,
) -> anyhow::Result<Option<Clicked>> {
    use crate::input::ax_actions;
    let pid = click.pid;
    let element_ptr = click.element.as_ptr();
    let element = element_ptr as AXUIElementRef;
    let plain = click.modifiers.is_empty();
    if plain {
        if let Some(selected) = ax_actions::select_nearest_container(element_ptr) {
            return Ok(Some(selected_container(click, selected).into()));
        }
    }
    let selection = ax_actions::capture_nearest_container_selection(element_ptr);
    if let Some((selection, aim)) = selection
        .as_ref()
        .and_then(|selection| Some((selection, click.pixel_target(selection.center()?)?)))
    {
        return select_by_click(click, selection, aim).map(Some);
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
        return focus_text_entry(click, role, aim).map(Some);
    }

    // On web content the press would be hollow: Chromium advertises and
    // performs AXPress only in screen-reader mode, which an embedder such as
    // Dia never enters, and AX returns success for a press never advertised.
    if !text::target_in_web_area(pid, Some(element_ptr), Some(click.wid)) {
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
    // This web content does not advertise AXPress, so a press would do nothing.
    Ok(clicked.then(|| click.clicked(aim.screen).into()))
}

/// The nearest list item, row or cell around the element took the selection.
pub(super) fn selected_container(click: &ElementClick, role: String) -> DeliveryOutcome {
    click
        .performed("AXSelected")
        .verified(EvidenceKind::AccessibilityReadback, "AXSelected is true")
        .note(Note::Ancestor { role })
}

/// Select a container that refused an AXSelected write by clicking it, proven by
/// read-back.
pub(super) fn select_by_click(
    click: &ElementClick,
    selection: &crate::input::ax_actions::SelectionReadback,
    aim: Aim,
) -> anyhow::Result<Clicked> {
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
        // The accessibility write was not available.
        return Ok(click
            .clicked(aim.screen)
            .verified(EvidenceKind::AccessibilityReadback, "AXSelected is stable")
            .note(Note::Ancestor {
                role: selection.role().to_owned(),
            })
            .into());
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
pub(super) struct BeforePress {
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
pub(super) fn landed_despite_error(
    click: &ElementClick,
    ax_action: &str,
    role: &str,
    before: BeforePress,
    err: AXError,
) -> Option<Clicked> {
    let element_ptr = click.element.as_ptr();
    let element = element_ptr as AXUIElementRef;
    let performed = || click.performed(ax_action);
    let despite = |seen: String| format!("{seen}, although the app returned AX error {err}");
    if let Some((window, title)) = &before.opened_from {
        if let Some(now) = unsafe { replaced_by_open(&before.wait, element, err, window, title) } {
            let sent = performed().evidence(
                EvidenceKind::WindowChange,
                despite(format!(
                    "the window's title went from \"{title}\" to \"{now}\""
                )),
            );
            return Some(sent.into());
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
            let sent = performed().verified(
                EvidenceKind::AccessibilityReadback,
                despite(format!("AXValue went from {was} to {now}")),
            );
            return Some(sent.into());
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
            return Some(selected_container(click, selected).into());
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
        ErroringPressWindowOutcome::Closed(closed) => format!("window {closed} closed"),
        ErroringPressWindowOutcome::OpenedSheet => {
            format!("a modal sheet opened over window {}", click.wid)
        }
    };
    let sent = performed().evidence(EvidenceKind::WindowChange, despite(shown));
    Some(sent.into())
}

/// The value AX reports for a control, as snapshots show it.
pub(super) fn state_value(element: AXUIElementRef) -> Option<String> {
    unsafe { crate::ax::bindings::copy_stringish_attr(element, "AXValue") }
        .map(|value| value.state_value)
}

pub(super) fn perform_ax_click(
    click: &ElementClick,
    target: ClickTarget,
    prior: Option<i32>,
    window_verified_open_at: Option<u64>,
) -> anyhow::Result<Clicked> {
    use crate::input::ax_actions::ensure_ax_action_enabled;
    let advertised = &target.actions;
    let center = target
        .frame
        .and_then(crate::ax::bindings::finite_screen_center);
    let (pid, window_id) = (click.pid, click.wid);
    let element_ptr = click.element.as_ptr();
    let element = element_ptr as AXUIElementRef;
    let ax_action = crate::ax::actions::wire_name(advertised, &click.action)?;
    let role = &target.identity.role;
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
        if let Some(outcome) = click_without_press(click, role, center)? {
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
    let wait = AxWait::arm(pid, &[AxSignal::ValueChanged, AxSignal::Title]);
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
        return landed_despite_error(click, ax_action, role, before, err).ok_or_else(|| {
            anyhow::anyhow!("AXUIElementPerformAction({ax_action}) returned {err}")
        });
    }

    let mut sent = click.performed(ax_action);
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
    let items = if opens_menu(ax_action, role) && role == "AXPopUpButton" {
        popup_options(element)
    } else {
        Vec::new()
    };
    sent = match menu_opened {
        Some(true) => sent
            .verified(EvidenceKind::AccessibilityReadback, "")
            .note(Note::MenuOpen { items }),
        Some(false) => sent.note(Note::MenuNotSeen {
            waited: MENU_OPEN_TIMEOUT,
        }),
        None if items.is_empty() => sent,
        None => sent.note(Note::MenuOpen { items }),
    };
    if let Some((x, y)) = center {
        CursorRegistry::emit_cursor_event(&click.cursor_key, x, y, true);
        OVERLAY.send(&click.cursor_key, OverlayCommand::ClickPulse { x, y });
    }
    Ok(Clicked {
        sent,
        needs_webkit_delay: needs_web_focus_settle(ax_action, role, || unsafe {
            in_web_area(element)
        }),
        unadvertised,
        page: page.map(|page| (page, pressed_at)),
    })
}

/// The options that a pressed popup button lists.
pub(super) fn popup_options(popup: AXUIElementRef) -> Vec<String> {
    unsafe { copy_children(popup) }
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
        .collect()
}

/// Whether this call waits to see the page react to a background web press.
/// `post_action_wait:"none"` asks the action to return without waiting, so the
/// press is reported `unverifiable` instead.
pub(super) fn watches_page_after_press() -> bool {
    cua_driver_core::post_action_wait::current()
        != cua_driver_core::post_action_wait::PostActionWait::None
}

/// Say what a dispatched AX click did and what it changed. AXPerformAction
/// returning success does not confirm the on-screen effect, so without a
/// read-back the click is unverifiable, or a suspected no-op when the driver
/// has evidence the press did nothing (see [`NoopSuspicion`]) and it opened no
/// window. The escalation names the rung that reaches the control.
///
/// A window the previous action's detached tail saw says nothing about this
/// press, so only `changes.new_windows` lifts a suspected no-op.
pub(super) fn ax_click_outcome(
    sent: DeliveryOutcome,
    suspicion: Option<NoopSuspicion>,
    changes: &Changes,
) -> DeliveryOutcome {
    let unproven = sent.record.effect != ActionEffect::Confirmed && changes.new_windows.is_empty();
    let sent = match suspicion.filter(|_| unproven) {
        None => sent,
        Some(suspicion) => {
            let (kind, way) = match suspicion {
                NoopSuspicion::UnadvertisedAction => (
                    EscalationKind::RetryWithPixelTarget,
                    "the element does not advertise this action, so click by pixel (x,y) off the \
                     screenshot from get_window_state",
                ),
                NoopSuspicion::BackgroundWebUnchanged => (
                    EscalationKind::RetryWithForegroundDelivery,
                    "the page did not change after the press, and some web controls act only for \
                     a focused page. Check the window first, since a press with no visible effect \
                     (a copy, a slow request) can still have acted, then retry with \
                     delivery_mode:\"foreground\" if the user allows the window to come forward",
                ),
            };
            sent.effect(ActionEffect::SuspectedNoop).escalate(kind, way)
        }
    };
    changes.after(sent)
}

/// Check `click`'s `action` before any dispatch. Element clicks take the
/// AX action names `map_action` knows, or a custom action the element
/// advertises, by its `custom_actions` name or raw envelope. A pixel click
/// also takes `focus`: the background focus rung that pixel `type_text`,
/// `press_key` and `scroll` use to put the keyboard focus on a point
/// (`focus_by_pixel`). It sets AXFocused on the element under the point
/// instead of pressing it.
pub(super) fn validate_click_action(
    action: &str,
    element_actions: Option<&[String]>,
) -> anyhow::Result<()> {
    let known = crate::input::ax_actions::map_action(action).map(|_| ());
    match element_actions {
        None if action == "focus" => Ok(()),
        Some(advertised) if known.is_err() => {
            crate::ax::actions::wire_name(advertised, action).map(|_| ())
        }
        _ => known,
    }
}

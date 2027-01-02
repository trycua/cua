// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A click on an element from a snapshot: its accessibility action, which the app takes without
//! coming to the front, proven by reading back what can be. An element that advertises no press
//! gets a selection, the caret or a pointer click instead, whichever it can take.

use super::link::{
    link_label, pixel_target_window_id, resolve_live_link_point, should_route_link_click_to_pixel,
    PixelElementOrigin,
};
use super::press::PressProbe;
pub(super) use crate::input::ax_actions::opens_menu;
use crate::{
    apps,
    ax::{
        bindings::{
            ancestry, copy_children, copy_element_attr, copy_string_attr,
            element_at_screen_position, finite_screen_center, is_self_or_ancestor, AXError,
            AXUIElementRef, Ax,
        },
        exact_target::{sheet_target, Host, SheetTarget},
        snapshot::{ClickTarget, RetainedElement},
        web_effect::{PageChange, PageProbe},
    },
    element_effect::{is_text_entry_role, supports_press, toggle_press_shows},
    events::{AxSignal, AxWait},
    input::ax_actions::{self, AfterPress, MenuCommit},
    input::mouse::{click_desktop, click_pid, Aim, PidClick},
    key_focus_guard::{stacked, KEY_FOCUS},
    os::{
        clicked_field::{takes_text, ClickedField},
        cover, event_transport,
        foreground::Guard,
        gate::{self, Asked},
        helper_surface::{Drawer, Hit},
        menu,
        pixel_focus::element_ptr_holds_keyboard_focus_sync,
        px_frame,
        refuse::input_failed,
        text,
    },
    window_change_detector::WindowChangeDetector,
    windows::{ActionWindowSnapshot, OnScreenWindows, WindowBounds, WindowDescription},
};
use cua_driver_core::{
    action_record::{ActionEffect, ActionTransport, ActualDelivery, EscalationKind, EvidenceKind},
    background_input::BackgroundAction,
    command::DeliveryMode,
    desktop_state::{desktop, Dispatch},
    element_token::STALE_TOKEN_ERROR,
    interactive_input::PointerButton,
    os::{notes, DeliveryOutcome, Refusal, RefusalCode},
    security_prompt::PromptInput,
};
use cursor_overlay::{CursorRegistry, OverlayCommand, OVERLAY};
use std::{
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

/// The element no longer is the one the snapshot saw.
pub(super) fn identity_changed() -> Refusal {
    Refusal::new(RefusalCode::StaleElementToken, STALE_TOKEN_ERROR)
}

/// Check modal coverage and keep what holds the element from the same AX walk.
pub(super) fn ensure_sheet_target(element: &RetainedElement) -> Result<Host<Ax>, Refusal> {
    match element.ax().and_then(sheet_target) {
        Some(SheetTarget::Clear(host)) => Ok(host),
        Some(SheetTarget::Blocked) | None => Err(Refusal::new(
            RefusalCode::TargetOccluded,
            "an attached sheet blocks this element, or its ancestry could not be read",
        )
        .reason("behind_sheet")),
    }
}

pub(super) fn ensure_observed_identity(element: &RetainedElement) -> Result<(), Refusal> {
    if element.observed_identity_is_current() {
        Ok(())
    } else {
        Err(identity_changed())
    }
}

/// A right-button press alias means the menu, so it never goes out as a left press.
pub(super) fn resolve_element_click_action(button: &str, action: String) -> String {
    if button == "right" && crate::input::ax_actions::map_action(&action).ok() == Some("AXPress") {
        "show_menu".into()
    } else {
        action
    }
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

/// AXPress on a radio button or checkbox that advertises it: a press whose
/// effect the control's own AXValue shows.
pub(super) fn is_toggle_press(ax_action: &str, role: &str, advertised: &[String]) -> bool {
    ax_action == "AXPress"
        && matches!(role, "AXRadioButton" | "AXCheckBox")
        && advertised.iter().any(|action| action == "AXPress")
}

/// AX errors that AppKit apps return from a press they performed (#3835). Cannot complete alone
/// proves nothing.
pub(super) fn press_error_may_have_acted(err: AXError) -> bool {
    use crate::ax::bindings::{
        kAXErrorActionUnsupported, kAXErrorAttributeUnsupported, kAXErrorFailure,
    };
    err == kAXErrorFailure
        || err == kAXErrorAttributeUnsupported
        || err == kAXErrorActionUnsupported
}

/// AX errors a press can return when it opened a modal sheet (#3835, #8432).
pub(super) fn press_error_may_have_opened_sheet(err: AXError) -> bool {
    press_error_may_have_acted(err) || err == crate::ax::bindings::kAXErrorCannotComplete
}

/// Whether WindowServer has no record of the window any more. A hidden, minimized or transparent
/// window still has one and can come back.
pub(super) fn window_closed(window_id: u32) -> bool {
    crate::windows::describe_window(window_id).is_none()
}

/// What proves within `timeout` that an erroring press reached the app: it closed one of the
/// element's windows, or opened a sheet over it. A window gone before the press does not count.
pub(super) fn press_window_outcome(
    open_before_press: &[u32],
    mut is_open: impl FnMut(&u32) -> bool,
    mut sheet_blocks_target: impl FnMut() -> bool,
    timeout: Duration,
    poll: Duration,
) -> Option<String> {
    if open_before_press.is_empty() {
        return None;
    }
    desktop().poll(Instant::now() + timeout, poll, || {
        if let Some(closed) = open_before_press.iter().find(|id| !is_open(id)) {
            return Some(format!("window {closed} closed"));
        }
        sheet_blocks_target().then(|| "a modal sheet opened over it".to_owned())
    })
}

/// Finder's AXOpen on a folder icon navigates the window, destroys the icon and returns -25205.
/// Such an open counts when the element is gone and the window has a new title, which is returned.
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

/// The value `read` settles on that satisfies `shows`, confirmed by one more read. Finder's toolbar
/// view switcher applies a press and still returns an AX error.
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
    /// A background press left the page unchanged. Some pages act only while their document has the
    /// focus (#4243).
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
    /// what was read about the window and who draws the link on the way.
    Link(Box<(Aim, PixelElementOrigin, ActionWindowSnapshot, Hit)>),
}

/// An element click that may be sent, with what its checks read.
pub(super) struct AdmittedClick {
    pub(super) click: ElementClick,
    target: ClickTarget,
    /// The element takes a pointer click at its centre instead of an action.
    pub(super) by_pointer: bool,
    /// Another process that draws the element.
    drawer: Option<Drawer>,
    windows: OnScreenWindows,
    /// The window as the gate read it, and the epoch of that read. Kept only
    /// when the gate read once.
    window: Option<(WindowDescription, u64)>,
    /// What the click says about the typing that follows, read right before it.
    field: OnceLock<Option<Arc<ClickedField>>>,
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
        let target = self.element.click_target().ok_or_else(identity_changed)?;
        crate::security_prompt::prove_press(self.prompt, pid, element)?;
        let drawer = self.admit_drawer()?;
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
        validate_click_action(&self.action, Some(&target.actions))
            .map_err(|error| Refusal::new(RefusalCode::InvalidArguments, error.to_string()))?;
        let route_link_to_pixel = should_route_link_click_to_pixel(
            &self.action,
            &self.button,
            &target.identity.role,
            &target.actions,
            target.actions_confirmed,
        );
        // Activation is a side effect itself, and a link's pixel click skips the write-time sheet
        // check.
        let in_web_content = (foreground || route_link_to_pixel)
            && ensure_sheet_target(&self.element)?.web_window.is_some();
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
                ensure_enabled(pid, ptr, "AXPress", false).map_err(|error| self.failed(error))?;
            }
            Dispatch::current().check()?;
            let aim = unsafe { resolve_live_link_point(element, &label, target_wid, center) }?;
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
            let hit = Hit::drawn_by(drawer);
            return Ok(Admitted::Link(Box::new((aim, origin, snapshot, hit))));
        }
        if by_pointer && foreground && apps::frontmost_pid() == Some(pid) {
            // Only a refusal ends the click here: activation can enable the
            // control, and delivery checks again.
            let enabled = ensure_enabled(pid, ptr, "click", false);
            if let Some(refusal) = enabled
                .err()
                .and_then(|error| error.downcast::<Refusal>().ok())
            {
                return Err(input_failed((pid, Some(wid)), true, refusal));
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
            drawer,
            windows,
            window,
            field: OnceLock::new(),
        })))
    }

    /// Who draws the element, when another process does and it may be acted on.
    fn admit_drawer(&self) -> Result<Option<Drawer>, Refusal> {
        let Some(element) = self.element.ax() else {
            return Ok(None);
        };
        let drawer = Drawer::of(self.pid, element);
        if let Some(drawer) = &drawer {
            drawer.admit(self.prompt, element)?;
        }
        Ok(drawer)
    }

    /// Input on its way to the element through accessibility.
    fn performed(&self, action: &str) -> DeliveryOutcome {
        DeliveryOutcome::sent(ActionTransport::MacosAxAction, self.mode).by(action)
    }

    /// A pointer click on its way to the screen point.
    fn clicked(&self, (x, y): (f64, f64)) -> DeliveryOutcome {
        DeliveryOutcome::sent(event_transport(self.mode), self.mode).at(x, y)
    }

    fn failed(&self, error: anyhow::Error) -> Refusal {
        let target = (self.pid, Some(self.wid));
        input_failed(target, self.mode.is_foreground(), error)
    }

    /// Whether the element still is there, uncovered and enabled.
    fn prove(&self) -> anyhow::Result<()> {
        let foreground = self.mode.is_foreground();
        Dispatch::current().check()?;
        if foreground {
            ensure_observed_identity(&self.element)?;
        }
        ensure_sheet_target(&self.element)?;
        ensure_enabled(self.pid, self.element.as_ptr(), "click", foreground)
    }

    /// Click the element's centre by mouse events to its process. AppKit hit-tests the window-local
    /// stamp, so an unrouted post never reaches the control (CUA-3797).
    fn routed_click(
        &self,
        center: (f64, f64),
        known_bounds: Option<&WindowBounds>,
    ) -> anyhow::Result<()> {
        let bounds = known_bounds
            .cloned()
            .or_else(|| crate::windows::window_bounds_by_id(self.wid))
            .ok_or_else(|| crate::windows::gone(self.wid))?;
        let aim = Aim::over(self.wid, center, &bounds);
        let delivery = PidClick::routed(self.mode.is_foreground());
        let button = super::pointer(&self.button);
        click_pid(self.pid, aim, button, self.count, delivery, &|| true).map(drop)
    }

    /// A pixel route needs fresh capture geometry and stricter admission.
    /// Never run either on the advertised AXPress path.
    pub(super) fn pixel_target(&self, center: (f64, f64)) -> Option<Aim> {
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

    /// What was clicked, when that tells where the next text belongs: a field, or another part of
    /// a page. A press on a native button leaves the text where it was.
    pub(super) fn field(&self) -> Option<Arc<ClickedField>> {
        self.field.get().cloned().flatten()
    }

    /// Read the focus while it still is where the click found it. Blocks.
    fn note_field(&self) {
        self.field.get_or_init(|| {
            let click = &self.click;
            let press = self.by_pointer
                || ax_actions::map_action(&click.action).is_ok_and(|action| action == "AXPress");
            if click.button != "left" || !press || self.drawer.is_some() {
                return None;
            }
            let (pid, element) = (click.pid, click.element.as_ptr());
            let role = self.target.identity.role.as_str();
            let entry = is_text_entry_role(role);
            if !entry && !text::is_browser_pid(pid) && !crate::browser::is_electron(pid) {
                return None;
            }
            let web = text::target_in_web_area(pid, Some(element), Some(click.wid));
            let takes_text = takes_text(role, web);
            (takes_text || web)
                .then(|| ClickedField::before_click(pid, &click.element, takes_text, web).into())
        });
    }

    /// [`Drawer::refuse_mouse`] for the element.
    pub(super) fn refuse_mouse(&self) -> Result<(), Refusal> {
        self.drawer.as_ref().map_or(Ok(()), |drawer| {
            drawer.refuse_mouse((self.click.pid, self.click.wid))
        })
    }

    /// Held modifier keys need the real input queue, and so does a part of the window that mouse
    /// events to the app don't reach.
    pub(super) fn needs_real_input(&self) -> bool {
        let beyond_mouse = |drawer: &Drawer| self.by_pointer && !drawer.takes_mouse();
        !self.click.modifiers.is_empty() || self.drawer.as_ref().is_some_and(beyond_mouse)
    }

    fn on_element(&self, sent: DeliveryOutcome) -> DeliveryOutcome {
        let identity = &self.target.identity;
        sent.on(
            identity.role.clone(),
            identity.title.clone().unwrap_or_default(),
        )
    }

    fn pointer_center(&self) -> Result<(f64, f64), Refusal> {
        self.center().ok_or_else(|| {
            Refusal::new(
                RefusalCode::ElementNotVisible,
                "the element has no usable on-screen bounds",
            )
        })
    }

    /// Perform the action while the window stays behind, and say what it
    /// changed. Blocks.
    pub(super) fn press(&self) -> Result<DeliveryOutcome, Refusal> {
        let click = &self.click;
        self.note_field();
        let prior = KEY_FOCUS.prior();
        let mut windows = self.windows.clone();
        let snapshot = WindowChangeDetector::snapshot_with_windows(prior, &mut windows);
        let stack = windows.as_deref().map(stacked);
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let guard = KEY_FOCUS.guard(click.pid, prior, "click.AXPress", stack.as_ref());
        let read_at = self.window.as_ref().map(|(_, epoch)| *epoch);
        let pressed = Dispatch::current().check().and_then(|()| {
            let unchanged = self.target.epoch == desktop().snapshot().epoch;
            let target = match unchanged {
                true => self.target.clone(),
                false => click.element.click_target().ok_or_else(identity_changed)?,
            };
            perform_ax_click(click, target, prior, read_at)
        });
        guard.finish();
        apps::invalidate_frontmost_pid_cache();
        crate::windows::invalidate_window_description_cache();
        let acted_at = Instant::now();
        let changes = snapshot.detect();
        apps::invalidate_frontmost_pid_cache();
        let clicked = pressed.map_err(|error| click.failed(error))?;
        let clicked = clicked.await_web_focus(click, acted_at);
        Ok(changes.after(self.on_element(clicked.finish())))
    }

    /// The pointer click of a window that stays behind. Blocks.
    pub(super) fn click_behind(&self) -> Result<DeliveryOutcome, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let (click, center) = (&self.click, self.pointer_center()?);
        self.note_field();
        let bounds = self.window.as_ref().map(|(window, _)| &window.bounds);
        let sent = click
            .prove()
            .and_then(|()| click.routed_click(center, bounds));
        sent.map_err(|error| click.failed(error))?;
        Ok(self.on_element(click.clicked(center)))
    }

    /// The action, or the pointer click, of a window in front.
    pub(super) fn click_in_front(&self, front: &Guard) -> Result<DeliveryOutcome, Refusal> {
        let click = &self.click;
        self.note_field();
        if !self.by_pointer {
            ensure_enabled(click.pid, click.element.as_ptr(), &click.action, true)
                .map_err(|error| click.failed(error))?;
            // AXPerformAction is synchronous, so its effect is under the hold.
            let clicked = front.send(|| {
                let target = click.element.click_target().ok_or_else(identity_changed)?;
                perform_ax_click(click, target, None, None)
            });
            let clicked = clicked.map_err(|error| click.failed(error))?;
            let clicked = clicked.await_web_focus(click, Instant::now());
            return Ok(self.on_element(clicked.finish()));
        }
        let center = self.pointer_center()?;
        click.prove().map_err(|error| click.failed(error))?;
        if self.needs_real_input() {
            front.await_reachable(click.prompt, center)?;
        } else {
            cover::refuse_outside_now((click.pid, click.wid), center)?;
        }
        let reachable = || front.prove_reachable(center);
        let sent = front.send(|| {
            if !self.needs_real_input() {
                return click.routed_click(center, None);
            }
            // The activation can have brought up a prompt.
            click.admit_drawer()?;
            let modifiers: Vec<&str> = click.modifiers.iter().map(String::as_str).collect();
            let button = super::pointer(&click.button);
            let (prompt, count) = (click.prompt, click.count);
            click_desktop(prompt, center, button, count, &modifiers, true, &reachable)
        });
        sent.map_err(|error| click.failed(error))?;
        let mut sent = click.clicked(center);
        if !front.assisted() {
            sent.record.actual_delivery = Some(ActualDelivery::Background);
        }
        Ok(self.on_element(sent))
    }
}

/// What a dispatched click did, as far as the driver can tell.
pub(super) struct Clicked {
    pub(super) sent: DeliveryOutcome,
    pub(super) needs_webkit_delay: bool,
    /// Set when the element did not advertise the action.
    pub(super) unadvertised: bool,
    pub(super) page: PageChange,
}

impl From<DeliveryOutcome> for Clicked {
    fn from(sent: DeliveryOutcome) -> Self {
        Self {
            sent,
            needs_webkit_delay: false,
            unadvertised: false,
            page: PageChange::Unknown,
        }
    }
}

impl Clicked {
    /// For a text input of a page, wait until the page moved its focus there, for what is left of
    /// `CUA_DRIVER_WEBKIT_SETTLE_MS` since `acted_at`.
    fn await_web_focus(mut self, click: &ElementClick, acted_at: Instant) -> Self {
        let total = cua_driver_core::pacing::webkit_settle_cap();
        if self.needs_webkit_delay && !total.is_zero() {
            let left = total.saturating_sub(acted_at.elapsed());
            if !wait_for_web_focus(click.pid, &click.element, left) {
                self.sent = self.sent.note(FOCUS_ELSEWHERE);
            }
        }
        self
    }

    pub(super) fn finish(self) -> DeliveryOutcome {
        let suspicion = self.noop_suspicion();
        suspected(self.sent, suspicion)
    }

    /// A moving page alone can neither confirm a press nor establish a no-op.
    pub(super) fn noop_suspicion(&self) -> Option<NoopSuspicion> {
        if self.sent.record.effect == ActionEffect::Confirmed {
            return None;
        }
        if self.unadvertised {
            return Some(NoopSuspicion::UnadvertisedAction);
        }
        (self.page == PageChange::Unchanged).then_some(NoopSuspicion::BackgroundWebUnchanged)
    }
}

/// Whether a background AXPress needs its window to be the app's key window. A native toolbar
/// control sends its action to the first responder through the key window (TextEdit's Bold flips
/// but the text stays). Pages run in their own process and take no part in this.
pub(super) fn press_needs_key_window(
    action: &str,
    front_pid: Option<i32>,
    pid: i32,
    native: impl FnOnce() -> bool,
) -> bool {
    action == "AXPress" && front_pid != Some(pid) && native()
}

/// Make the target window key inside its app without raising or activating anything, and wait until
/// the app took it. Nothing is sent while an earlier press still holds it so.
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

const FOCUS_ELSEWHERE: &str = "The focus is on another element now.";

/// Quiet time after a press before a web field is asked for focus: WebKit drops the write
/// meanwhile.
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

/// Wait until `element` has the focus on two reads. WebKit does not move the DOM focus for a press
/// on a `<textarea>`, and Chromium moves it inside the page while the address bar keeps the
/// keyboard. The text typed next would go to the field focused before, so the driver asks for the
/// focus with a write. A page that never reports focus costs `cap`.
pub(super) fn wait_for_web_focus(pid: i32, element: &RetainedElement, cap: Duration) -> bool {
    let cap = cap.max(FOCUS_REQUEST_FLOOR);
    let el = element.as_ptr();
    let start = Instant::now();
    let mut attempts = 0u32;
    let mut last_attempt = None;
    ax_actions::watch_window(pid, 0);
    let wait = AxWait::arm(pid, &[AxSignal::FocusedElement]);
    ax_actions::wait_for_focus(cap, Duration::from_millis(8), Some(&wait), || {
        if unsafe { element_ptr_holds_keyboard_focus_sync(pid, None, el, false, false) } {
            return true;
        }
        let elapsed = start.elapsed();
        if focus_request_due(elapsed, attempts, last_attempt) {
            attempts += 1;
            last_attempt = Some(elapsed);
            let _ = crate::input::ax_actions::focus_element(el);
        }
        false
    })
}

/// Whether a press must wait for the page to move its focus: only a text input of web content has a
/// DOM focus to settle.
pub(super) fn needs_web_focus_settle(
    ax_action: &str,
    role: &str,
    in_web_area: impl FnOnce() -> bool,
) -> bool {
    ax_action == "AXPress" && takes_text(role, true) && in_web_area()
}

/// Whether `element` or an ancestor inside its window is a web area.
pub(super) unsafe fn in_web_area(element: AXUIElementRef) -> bool {
    ancestry(element, text::MAX_WEB_AREA_DEPTH)
        .map(|node| copy_string_attr(*node, "AXRole").unwrap_or_default())
        .take_while(|role| role != "AXWindow")
        .any(|role| role == "AXWebArea")
}

/// Focus a text field for a click and read the focus back. A write that does not stick is followed
/// by a pointer click at its centre.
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
        anyhow::bail!(Refusal::background(format!(
            "the {role} did not take the keyboard focus, and its centre can't be clicked"
        )));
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
        sent.note(FOCUS_ELSEWHERE)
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

/// Click an element with no working AXPress by what it can take instead; `None` when nothing fits.
/// A label or row of an AppKit collection is one: a verified AXSelected write beats a hollow press.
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

    // A click on a text role means "put the caret here". Any selectable ancestor keeps the
    // selection path, so that clicking a Finder file's label never starts a rename.
    let aim = || center.and_then(|point| click.pixel_target(point));
    if is_text_entry_role(role) && selection.is_none() {
        return focus_text_entry(click, role, aim).map(Some);
    }

    // Date and time segments take keyboard focus even though they aren't text roles.
    // If AX focus fails, keep the guarded pointer route below.
    if selection.is_none() && role == "AXIncrementor" && text::is_date_or_time_segment(element) {
        if let Ok(focused) = focus_text_entry(click, role, || None) {
            return Ok(Some(focused));
        }
    }

    // Chromium performs AXPress only in screen-reader mode, and AX reports success all the same.
    if !text::target_in_web_area(pid, Some(element_ptr), Some(click.wid)) {
        return Ok(None);
    }
    // The element under the point is pinned and must still be there right before mouse-down. A
    // child that the hover reveals, such as a card's Delete button, must not take a click meant for
    // the card.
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

fn around(role: &str) -> String {
    format!("The {role} around it took the action.")
}

/// The nearest list item, row or cell around the element took the selection.
pub(super) fn selected_container(click: &ElementClick, role: String) -> DeliveryOutcome {
    click
        .performed("AXSelected")
        .verified(EvidenceKind::AccessibilityReadback, "AXSelected is true")
        .note(around(&role))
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
        // The container's centre can lie elsewhere than the element's.
        let target = (click.pid, click.wid);
        cover::await_reachable(click.prompt, target, aim.screen, || {})?;
        let reachable = || -> anyhow::Result<()> {
            cover::refuse_unreachable(target, aim.screen)?;
            Ok(())
        };
        click_desktop(
            click.prompt,
            aim.screen,
            left,
            1,
            &modifiers,
            true,
            &reachable,
        )?;
    } else {
        let delivery = PidClick::routed(click.mode.is_foreground());
        click_pid(click.pid, aim, left, 1, delivery, &|| true)?;
    }
    // AppKit may publish a transient selection while it still resolves the gesture, so the state
    // must hold for the whole stability window.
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
            .note(around(selection.role()))
            .into());
    }
    if !modified {
        anyhow::bail!(Refusal::uncertain(format!(
            "the click did not select the element (AXSelected {last_observation:?})"
        )));
    }
    anyhow::bail!(Refusal::uncertain(format!(
        "the modified click did not change the selection as it should (AXSelected before \
         {before}, after {last_observation:?})"
    )))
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
        let until = Dispatch::current().limit(Instant::now() + SELECTION_READBACK_TIMEOUT);
        if let Some(now) = settled_value(
            &before.wait,
            |now| toggle_press_shows(role, was, now),
            || state_value(&click.element, until),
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
    // Finder rows can advertise a press that fails. Select the row then, unless the press changed
    // something.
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
    // A button that closes its window or opens a sheet over it can return an error before the app
    // answers. No sheet was there before the press, so either change shows that it ran.
    let sheet_opened = || {
        press_error_may_have_opened_sheet(err)
            && matches!(
                click.element.ax().and_then(sheet_target),
                Some(SheetTarget::Blocked)
            )
    };
    let shown = press_window_outcome(
        &before.open_windows,
        |id| !window_closed(*id),
        sheet_opened,
        SELECTION_READBACK_TIMEOUT,
        SELECTION_READBACK_POLL,
    )?;
    let sent = performed().evidence(EvidenceKind::WindowChange, despite(shown));
    Some(sent.into())
}

/// The erroring-toggle path needs only the scalar value, even when the
/// control did not expose a window for the regular press readback.
fn state_value(element: &RetainedElement, until: Instant) -> Option<String> {
    element.ax()?.read_until(until, |el| unsafe {
        crate::ax::bindings::copy_stringish_attr(el, "AXValue").map(|value| value.state_value)
    })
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
    let item = click.element.ax().ok_or_else(identity_changed)?;
    let element = **item;
    let element_ptr = element as usize;
    let ax_action = crate::ax::actions::wire_name(advertised, &click.action)?;
    let role = &target.identity.role;
    let watch_page = watches_page_after_press();
    ensure_ax_action_enabled(element_ptr, ax_action)?;

    let unadvertised = !advertised.iter().any(|action| action == ax_action);
    let press = ax_action == "AXPress";
    let desktop_changed = || target.epoch != desktop().snapshot().epoch;
    // Chromium in screen-reader mode advertises a press on a date segment that does nothing.
    let segment = press && role == "AXIncrementor" && text::is_date_or_time_segment(element);
    if press && (unadvertised || segment) {
        ensure_sheet_target(&click.element)?;
        if desktop_changed() {
            ensure_observed_identity(&click.element)?;
        }
        Dispatch::current().admit()?;
        if let Some(outcome) = click_without_press(click, role, center)? {
            return Ok(outcome);
        }
    }

    let opened_from = (ax_action == "AXOpen" && !unadvertised)
        .then(|| unsafe { window_before_open(element) })
        .flatten();
    let primed = !click.mode.is_foreground()
        && prime_key_window_for_background_press(click, ax_action, prior)?;
    let host = ensure_sheet_target(&click.element)?;
    let web = host.web_window.is_some();
    let probe = watch_page && !click.mode.is_foreground() && press && web;
    // The windows this press can close: the addressed one and, when that is
    // only the parent, the sheet the element is in (#10318).
    let own_sheet = host.sheet_window_id().filter(|own| *own != window_id);
    let page = host
        .web_window
        .filter(|_| probe)
        .and_then(|window| PageProbe::before_press(pid, role, window));
    let after = AfterPress::for_click(item, ax_action, role, web, watch_page);
    let opening = matches!(after, AfterPress::Opening);
    let menu_lookup = after.waits_for_menu();
    if menu_lookup {
        ax_actions::watch_window(pid, window_id);
    }
    // Capture after the page scan has flushed any pending Chromium updates.
    let observe_control = press && !unadvertised && !menu_lookup && supports_press(role);
    let readback = click
        .element
        .ax()
        .filter(|_| observe_control)
        .and_then(|el| PressProbe::before(el, own_sheet.unwrap_or(window_id), web.then_some(pid)));
    // Preserve the prior value for an erroring press without a second IPC.
    let toggle = is_toggle_press(ax_action, role, advertised)
        .then(|| match &readback {
            Some(probe) => probe.value().map(str::to_owned),
            None => state_value(
                &click.element,
                Dispatch::current().limit(Instant::now() + super::press::BEFORE),
            ),
        })
        .flatten();
    // A readback, page scan or menu lookup may have yielded to a newly opened sheet.
    let probed = observe_control || probe || menu_lookup;
    if probed {
        ensure_sheet_target(&click.element)?;
    }
    let time_passed = (press && unadvertised) || primed || probed;
    if time_passed || role == "AXMenuButton" || desktop_changed() {
        ensure_observed_identity(&click.element)?;
        ensure_ax_action_enabled(element_ptr, ax_action)?;
    }
    // The gate's own read of the window stands while no window changed since.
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
    let wait = AxWait::for_element(pid);
    let pressed_at = Instant::now();
    let commit = match after.press(pid, item, ax_action) {
        Ok(commit) => commit,
        Err(err) => {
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
    };

    let mut sent = commit.confirm(click.performed(ax_action));
    let items = if opens_menu(ax_action, role) && role == "AXPopUpButton" {
        popup_options(element)
    } else {
        Vec::new()
    };
    if opening && commit != MenuCommit::Opened {
        sent = sent.note("No menu showed yet; read the window before pressing again.");
    } else if opening || !items.is_empty() {
        sent = sent.note(notes::menu_open(&items));
    }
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
        page: PageChange::Unknown,
    }
    .observe(readback, page, &wait, pressed_at, watch_page))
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

/// Whether this call waits to see the page react: `post_action_wait:"none"` asks not to.
pub(super) fn watches_page_after_press() -> bool {
    cua_driver_core::post_action_wait::current()
        != cua_driver_core::post_action_wait::PostActionWait::None
}

/// AX success alone does not confirm a click. Only a window that is new now, not one the previous
/// action opened late, lifts a suspected no-op.
pub(super) fn suspected(
    sent: DeliveryOutcome,
    suspicion: Option<NoopSuspicion>,
) -> DeliveryOutcome {
    match suspicion.filter(|_| sent.record.effect != ActionEffect::Confirmed) {
        None => sent,
        Some(suspicion) => {
            let (kind, way) = match suspicion {
                NoopSuspicion::UnadvertisedAction => (
                    EscalationKind::RetryWithPixelTarget,
                    "the element does not advertise this action",
                ),
                NoopSuspicion::BackgroundWebUnchanged => (
                    EscalationKind::RetryWithForegroundDelivery,
                    "the page did not change after the press, and some web controls act only for \
                     a focused page; check the window first, since a press without a visible \
                     effect can still have acted",
                ),
            };
            sent.effect(ActionEffect::SuspectedNoop).escalate(kind, way)
        }
    }
}

/// Check `click`'s `action` before any dispatch: an action `map_action` knows, a custom one the
/// element advertises, or for a point `focus`, which `focus_by_pixel` uses.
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

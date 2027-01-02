// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Press one key, with modifiers. In the background a menu shortcut goes through its menu item, and
//! any other key to the process while the window is its key window.

use super::{
    clicked_field::{ClickedField, KeyUse},
    cursor::{position_desktop_keyboard_cursor, position_keyboard_cursor_with_bounds},
    event_transport,
    foreground::{Front, Guard},
    gate::{self, Asked, SnapshotGateOutcome, Stalled},
    guarded::{run_guarded_with_snapshot, run_input},
    key_scope::{
        acquire_key_scope, locked_keys_may_send, locked_pixel_refusal, window_keyboard_action,
        KeyScopeHints, LOCKED_KEYS_STOPPED,
    },
    menu::{
        equivalent::{self, Combo, Equivalent, Ran, Subject},
        raise,
    },
    pixel_focus::focus_by_pixel,
    popup::is_page_drawn_dropdown_within,
    refuse::needs_window,
    text::{
        classify_target_web_area, is_browser_pid, is_chromium_embedder, web_readback_is_untrusted,
        window_focus_is_browser_chrome_field, WebAreaClassification,
    },
    timing::Steps,
    Native,
};
use crate::{
    apps,
    ax::{
        bindings::{AXUIElementRef, Ax},
        exact_target::{
            addressed_or_focused, nearest_window_ancestor_bounded, owning_window_id_within,
            probe_focused_element_of_pid_within, read_role_within, window_has_sheet_child_within,
            window_id_checked_within, AxWindowId, FocusedProbe, GATE_PHASE_AX,
            GATE_PHASE_WINDOWSERVER,
        },
        responsiveness::AxIpcStop,
        snapshot::RetainedElement,
    },
    element_effect::{Action, State},
    event_cache::Bounded,
    events::{active_focused_element_observer_state, AxWait},
    input::{
        ax_actions,
        keyboard::{
            is_screen_sharing_pid, opens_popup_menu, press_key, press_key_bare_global,
            press_key_direct, press_key_global, press_key_while, KeyForwarder,
        },
        skylight::{self, ForegroundTarget, WindowKeyScope},
    },
    key_focus_guard::menu_would_raise_within,
    window_change_detector::WindowChangeDetector,
    windows::{
        ActionWindowSnapshot, FocusedElementStamp, InvalidateWindowCacheGuard, OnScreenWindows,
        PanelRoute,
    },
};
use cua_driver_core::os::Sent;
use cua_driver_core::{
    action_record::{ActionTransport, EscalationKind, EvidenceKind},
    background_input::{refusal_codes, BackgroundAction, BackgroundRefusal},
    command::DeliveryMode,
    desktop_state::{desktop, spawn_blocking, Dispatch},
    os::{notes, Aimed, Attempt, DeliveryOutcome, Input, Key, Refusal},
};
use std::{
    cell::Cell,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

fn validate_post_target(pid: i32) -> anyhow::Result<()> {
    // Posting is a void call that proves nothing, but a process that is gone can be refused before.
    apps::process_exists(pid).map_err(|error| {
        anyhow::anyhow!("target pid {pid} is not available for event posting: {error}")
    })
}

fn dispatch_with_ax_oracle_with<E, W: PartialEq>(
    resolve_element: impl FnOnce() -> Option<E>,
    mut classify_web_area: impl FnMut(&E) -> WebAreaClassification,
    mut read_state: impl FnMut(&E, Instant) -> Option<State<W>>,
    dispatch: impl FnOnce() -> anyhow::Result<()>,
    wait: &AxWait<'_>,
) -> anyhow::Result<bool> {
    let baseline = resolve_element().and_then(|el| {
        let area = classify_web_area(&el);
        if web_readback_is_untrusted(area) {
            return None;
        }
        let until = Dispatch::current().limit(Instant::now() + AX_ORACLE_WAIT);
        let before = read_state(&el, until)?;
        before.accepts_key().then_some((el, area, before))
    });
    dispatch()?;
    let Some((el, mut area, before)) = baseline else {
        return Ok(false);
    };
    // An incomplete ancestor walk is provisional. Never credit a web echo
    // (or a still-unclassified control) for a PID-routed key.
    let changed = wait.element_readback(AX_ORACLE_WAIT, true, |until, _| {
        if area == WebAreaClassification::Incomplete {
            area = classify_web_area(&el);
        }
        match area {
            WebAreaClassification::Incomplete => None,
            WebAreaClassification::NonWebContent => {
                let now = read_state(&el, until)?;
                before.changed(&now, Action::Key).then_some(true)
            }
            _ => Some(false),
        }
    });
    Ok(changed.unwrap_or(false))
}

fn dispatch_with_ax_oracle(
    pid: i32,
    window_id: Option<u32>,
    explicit_element_ptr: Option<usize>,
    cached_focused: Option<Option<Ax>>,
    dispatch: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<bool> {
    let wait = AxWait::for_element(pid);
    dispatch_with_ax_oracle_with(
        || match (explicit_element_ptr, cached_focused) {
            (None, Some(element)) => element,
            _ => addressed_or_focused(pid, window_id, explicit_element_ptr),
        },
        |el| classify_target_web_area(pid, Some(**el as usize), window_id),
        State::read,
        dispatch,
        &wait,
    )
}

/// Longest the oracle waits for the element to publish the key's effect.
const AX_ORACLE_WAIT: Duration = Duration::from_millis(60);

/// The outcome of a posted key. `chromium` marks an unverifiable background key
/// for a Chromium or Electron app, which may drop it.
fn pressed(confirmed: bool, mode: DeliveryMode, chromium: bool) -> DeliveryOutcome {
    let sent = DeliveryOutcome::sent(event_transport(mode), mode);
    if confirmed {
        return sent.verified(
            EvidenceKind::AccessibilityReadback,
            "the same native AX element changed value or selection after the key post",
        );
    }
    let sent = sent.evidence(
        EvidenceKind::NativeApiResult,
        if mode.is_foreground() {
            "the key events were constructed and the foreground HID post was attempted"
        } else {
            "the key events were constructed and the PID-routed post was attempted"
        },
    );
    if !chromium {
        return sent;
    }
    sent.note("A Chromium app can drop keys sent to it in the background.")
        .escalate(
            EscalationKind::RetryWithForegroundDelivery,
            "a Chromium app can drop background keys",
        )
}

/// Whether a background key opens a popup's menu and has to be checked against a covered one.
fn key_may_open_background_popup(
    foreground: bool,
    pixel_form: bool,
    key: &str,
    modifiers: &[&str],
) -> bool {
    !foreground && !pixel_form && opens_popup_menu(key, modifiers)
}

/// Whether the post-gate popup check should run for a window-addressed key.
/// Under a locked screen (`under_lock`) AX queries cannot read popups, and
/// foreground / pixel-form / non-popup keys do not require the check.
fn should_run_popup_check(
    foreground: bool,
    under_lock: bool,
    pixel_form: bool,
    key: &str,
    modifiers: &[&str],
) -> bool {
    !under_lock && key_may_open_background_popup(foreground, pixel_form, key, modifiers)
}

/// Whether `window_id` may involve an attached `AXSheet` based on the gate's
/// proof. When `gate` confirmed an exact top-level `AXWindow` membership and
/// the focused window is not a sheet of `window_id`, `popup_check` can skip the
/// `AXChildren` sheet scan on `AXWindow`.
fn target_may_have_sheets(
    ax_target_exact: bool,
    focused_window: Option<AxWindowId>,
    window_id: u32,
) -> bool {
    !ax_target_exact || focused_window.is_some_and(|w| w.own != w.root && w.is(window_id))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PopupCheckObservation<E> {
    in_window: Option<E>,
    element_window: Option<u32>,
}

struct PopupCheckResult<E> {
    refusal: Option<Refusal>,
    /// Authoritative focused-element observation safe to seed into
    /// `ActionWindowSnapshot`. Always `None` for explicit `element_token`
    /// targets, unresolved probe errors, or unresolved window ancestry so a
    /// timed-out or incomplete probe never poisons downstream key-scope hints.
    observed: Option<PopupCheckObservation<E>>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct PopupElementDetails {
    current: String,
    label: String,
}

unsafe fn read_popup_details_within(
    element: AXUIElementRef,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> PopupElementDetails {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire))
        || deadline.is_some_and(|d| Instant::now() >= d)
    {
        return PopupElementDetails::default();
    }
    let [value, title, description] = crate::ax::batch::copy_string_attrs_within_cancellable(
        element,
        ["AXValue", "AXTitle", "AXDescription"],
        deadline,
        cancel,
    )
    .0;
    let label = match title {
        Some(title) if !title.is_empty() => title,
        _ => description.unwrap_or_default(),
    };
    PopupElementDetails {
        current: value.unwrap_or_default(),
        label,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PopupWorkerStop {
    WindowServerTimeout,
    Ax(AxIpcStop),
}

type CachedFocusedElement = (Option<Ax>, Option<u32>, FocusedElementStamp);
type PopupWorkerSuccess = (
    Option<Refusal>,
    OnScreenWindows,
    Option<CachedFocusedElement>,
);

trait PopupCheckOps {
    type Element: Clone;

    fn probe_focused(&mut self) -> Result<FocusedProbe<Self::Element>, AxIpcStop>;
    fn read_role(&mut self, element: &Self::Element) -> Result<Option<String>, AxIpcStop>;
    #[allow(clippy::type_complexity)]
    fn read_role_and_window(
        &mut self,
        element: &Self::Element,
    ) -> Result<(Option<String>, Option<Self::Element>), AxIpcStop>;
    fn window_id(&mut self, window: &Self::Element) -> Result<Option<u32>, AxIpcStop>;
    fn owning_window_id(&mut self, window: &Self::Element)
        -> Result<Option<AxWindowId>, AxIpcStop>;
    fn window_has_sheet_child(&mut self, window: &Self::Element) -> Result<bool, AxIpcStop>;
    fn nearest_window_ancestor(
        &mut self,
        element: &Self::Element,
    ) -> Result<Option<AxWindowId>, AxIpcStop>;
    fn popup_menu_is_open(&mut self, element: &Self::Element) -> Result<bool, AxIpcStop>;
    fn menu_would_raise(&mut self) -> bool;
    fn is_page_drawn_dropdown(&mut self, element: &Self::Element) -> bool;
    fn read_popup_details(&mut self, element: &Self::Element) -> PopupElementDetails;
}

struct LivePopupCheckOps<'a> {
    pid: i32,
    deadline: Instant,
    cancel: &'a AtomicBool,
    would_raise: bool,
}

impl PopupCheckOps for LivePopupCheckOps<'_> {
    type Element = Ax;

    fn probe_focused(&mut self) -> Result<FocusedProbe<Self::Element>, AxIpcStop> {
        probe_focused_element_of_pid_within(self.pid, Some(self.deadline), Some(self.cancel))
    }

    fn read_role(&mut self, element: &Self::Element) -> Result<Option<String>, AxIpcStop> {
        unsafe { read_role_within(**element, Some(self.deadline), Some(self.cancel)) }
    }

    fn read_role_and_window(
        &mut self,
        element: &Self::Element,
    ) -> Result<(Option<String>, Option<Self::Element>), AxIpcStop> {
        unsafe {
            crate::ax::batch::read_role_and_window_within(
                **element,
                Some(self.deadline),
                Some(self.cancel),
            )
        }
    }

    fn window_id(&mut self, window: &Self::Element) -> Result<Option<u32>, AxIpcStop> {
        unsafe { window_id_checked_within(**window, Some(self.deadline), Some(self.cancel)) }
    }

    fn owning_window_id(
        &mut self,
        window: &Self::Element,
    ) -> Result<Option<AxWindowId>, AxIpcStop> {
        unsafe { owning_window_id_within(**window, Some(self.deadline), Some(self.cancel)) }
    }

    fn window_has_sheet_child(&mut self, window: &Self::Element) -> Result<bool, AxIpcStop> {
        unsafe { window_has_sheet_child_within(**window, Some(self.deadline), Some(self.cancel)) }
    }

    fn nearest_window_ancestor(
        &mut self,
        element: &Self::Element,
    ) -> Result<Option<AxWindowId>, AxIpcStop> {
        unsafe {
            nearest_window_ancestor_bounded(**element, Some(self.deadline), Some(self.cancel))
        }
    }

    fn popup_menu_is_open(&mut self, element: &Self::Element) -> Result<bool, AxIpcStop> {
        ax_actions::popup_menu_is_open_within(**element, Some(self.deadline), Some(self.cancel))
    }

    fn menu_would_raise(&mut self) -> bool {
        self.would_raise
    }

    fn is_page_drawn_dropdown(&mut self, element: &Self::Element) -> bool {
        is_page_drawn_dropdown_within(self.pid, **element, Some(self.deadline), Some(self.cancel))
    }

    fn read_popup_details(&mut self, element: &Self::Element) -> PopupElementDetails {
        unsafe { read_popup_details_within(**element, Some(self.deadline), Some(self.cancel)) }
    }
}

fn resolve_popup_window_with<O: PopupCheckOps>(
    element: &O::Element,
    ax_window: Option<&O::Element>,
    target_window_id: u32,
    window_has_sheets: bool,
    ops: &mut O,
) -> Result<Option<AxWindowId>, AxIpcStop> {
    if let Some(window) = ax_window {
        let raw_id = ops.window_id(window)?;
        let mut resolved = match raw_id {
            Some(id) if id == target_window_id && !window_has_sheets => {
                // `gate` confirmed an exact top-level window with no active
                // sheet on it, so `AXWindow`'s CGWindowID is already exact.
                return Ok(Some(AxWindowId::window(id)));
            }
            Some(id) if !window_has_sheets => {
                if ops.read_role(window)?.as_deref() == Some("AXSheet") {
                    ops.owning_window_id(window)?
                } else {
                    Some(AxWindowId::window(id))
                }
            }
            _ => ops.owning_window_id(window)?,
        };
        if window_has_sheets && ops.window_has_sheet_child(window)? {
            resolved = ops.nearest_window_ancestor(element)?.or(resolved);
        }
        if resolved.is_some() {
            return Ok(resolved);
        }
    }
    ops.nearest_window_ancestor(element)
}

/// Refusal for a key that would open a closed popup's menu in a covered window.
/// A web menu button raises nothing.
///
/// Batches `["AXRole", "AXWindow"]` in one IPC, short-circuits on every
/// non-`AXPopUpButton` before touching `AXChildren` or popup state, skips
/// `copy_children(window)` when `window_has_sheets` is `false`, and propagates
/// [`AxIpcStop`] rather than swallowing timeouts as absence.
fn popup_key_refusal_with<O: PopupCheckOps>(
    pid: i32,
    window_id: u32,
    element_index: Option<usize>,
    explicit_element: Option<O::Element>,
    window_has_sheets: bool,
    doing: &str,
    ops: &mut O,
) -> Result<PopupCheckResult<O::Element>, AxIpcStop> {
    let (element, observed) = match explicit_element {
        Some(element) => {
            if ops.read_role(&element)?.as_deref() != Some("AXPopUpButton") {
                return Ok(PopupCheckResult {
                    refusal: None,
                    observed: None,
                });
            }
            (Some(element), None)
        }
        None => match ops.probe_focused()? {
            FocusedProbe::Absent => {
                return Ok(PopupCheckResult {
                    refusal: None,
                    observed: Some(PopupCheckObservation {
                        in_window: None,
                        element_window: None,
                    }),
                });
            }
            FocusedProbe::Unresolved => {
                return Ok(PopupCheckResult {
                    refusal: None,
                    observed: None,
                });
            }
            FocusedProbe::Element(element) => {
                let (role, ax_window) = ops.read_role_and_window(&element)?;
                if role.as_deref() != Some("AXPopUpButton") {
                    let observed = match ax_window {
                        Some(window) => match ops.window_id(&window)? {
                            Some(wid) if wid == window_id => Some(PopupCheckObservation {
                                in_window: Some(element),
                                element_window: Some(wid),
                            }),
                            // Leave `observed = None` when `wid != window_id` rather
                            // than caching `in_window = None`: even when
                            // `window_has_sheets` is `false`, `AXWindow` may be an
                            // attached `AXSheet` with its own CGWindowID, and caching
                            // `in_window = None` would cause `dispatch_with_ax_oracle`
                            // to skip AX confirmation.
                            _ => None,
                        },
                        None => None,
                    };
                    return Ok(PopupCheckResult {
                        refusal: None,
                        observed,
                    });
                }

                let resolved_window = resolve_popup_window_with(
                    &element,
                    ax_window.as_ref(),
                    window_id,
                    window_has_sheets,
                    ops,
                )?;
                let observed = resolved_window.map(|window| PopupCheckObservation {
                    in_window: window.is(window_id).then(|| element.clone()),
                    element_window: Some(window.own),
                });
                let in_window = resolved_window
                    .is_some_and(|w| w.is(window_id))
                    .then_some(element);
                (in_window, observed)
            }
        },
    };

    let refusal = match element {
        Some(element)
            if !ops.popup_menu_is_open(&element)?
                && ops.menu_would_raise()
                && !ops.is_page_drawn_dropdown(&element) =>
        {
            let details = ops.read_popup_details(&element);
            let target = match element_index {
                Some(_) => raise::describe(element_index, "AXPopUpButton", &details.label),
                None => format!("the focused AXPopUpButton \"{}\"", details.label),
            };
            Some(raise::popup_refusal(
                (pid, window_id),
                &format!("{doing} on {target}"),
                &details.current,
            ))
        }
        _ => None,
    };

    Ok(PopupCheckResult { refusal, observed })
}

fn build_cached_focused_observation<E>(
    pid: i32,
    connected: bool,
    epoch: u64,
    focus_obs: Option<(u64, u64)>,
    observed: Option<PopupCheckObservation<E>>,
) -> Option<(Option<E>, Option<u32>, FocusedElementStamp)> {
    let obs = observed?;
    let pid_u32 = u32::try_from(pid).ok()?;
    let (observer_generation, focus_epoch) = focus_obs?;
    connected.then_some((
        obs.in_window,
        obs.element_window,
        FocusedElementStamp {
            pid: pid_u32,
            observer_generation,
            epoch,
            focus_epoch,
        },
    ))
}

#[allow(clippy::too_many_arguments)]
fn run_popup_worker_with<O: PopupCheckOps, S>(
    pid: i32,
    window_id: u32,
    element_index: Option<usize>,
    window_has_sheets: bool,
    doing: &str,
    menu_would_raise: impl FnOnce() -> bool,
    after_windowserver_expired: impl FnOnce() -> bool,
    enter_ax_phase: impl FnOnce() -> (Option<O::Element>, S),
    ops: &mut O,
) -> Result<(PopupCheckResult<O::Element>, Option<S>), PopupWorkerStop> {
    if !menu_would_raise() {
        return Ok((
            PopupCheckResult {
                refusal: None,
                observed: None,
            },
            None,
        ));
    }
    if after_windowserver_expired() {
        return Err(PopupWorkerStop::WindowServerTimeout);
    }
    let (explicit_element, stamp_state) = enter_ax_phase();
    let result = popup_key_refusal_with(
        pid,
        window_id,
        element_index,
        explicit_element,
        window_has_sheets,
        doing,
        ops,
    )
    .map_err(PopupWorkerStop::Ax)?;
    Ok((result, Some(stamp_state)))
}

fn popup_check_stop_refusal(pid: i32, window_id: u32, stop: AxIpcStop) -> Refusal {
    let reason = match stop {
        AxIpcStop::AppUnresponsive => format!(
            "accessibility check for pid {pid} window {window_id} stopped answering before verifying popup state; refusing fail-closed without sending input"
        ),
        AxIpcStop::Timeout => format!(
            "accessibility check for pid {pid} window {window_id} timed out within the {:.1} s background gate deadline; refusing fail-closed without sending input",
            gate::HARD_DEADLINE.as_secs_f64()
        ),
    };
    gate::gate_refusal(
        pid,
        window_id,
        BackgroundRefusal {
            code: refusal_codes::APP_UNRESPONSIVE,
            reason,
            advice: None,
        },
    )
}

fn apply_popup_check_outcome(
    action_snapshot: &mut ActionWindowSnapshot,
    pid: i32,
    window_id: u32,
    outcome: Result<Result<PopupWorkerSuccess, PopupWorkerStop>, Stalled>,
) -> Result<(), Refusal> {
    match outcome {
        Ok(Ok((refusal, windows, cached))) => {
            *action_snapshot.on_screen_mut() = windows;
            if let Some(refusal) = refusal {
                return Err(refusal);
            }
            if let Some((in_window, element_window, stamp)) = cached {
                action_snapshot.seed_focused_element(window_id, in_window, element_window, stamp);
            }
            Ok(())
        }
        Ok(Err(PopupWorkerStop::WindowServerTimeout)) => {
            Err(gate::stalled_refusal(pid, window_id, Stalled::WindowServer))
        }
        Ok(Err(PopupWorkerStop::Ax(stop))) => Err(popup_check_stop_refusal(pid, window_id, stop)),
        Err(stalled) => Err(gate::stalled_refusal(pid, window_id, stalled)),
    }
}

async fn run_after_gate_popup_check_with<F, Fut>(
    pid: i32,
    window_id: u32,
    gate_outcome: SnapshotGateOutcome,
    gate_deadline: Instant,
    now: Instant,
    run_popup: F,
) -> Result<(), Refusal>
where
    F: FnOnce(Duration, bool) -> Fut,
    Fut: std::future::Future<Output = Result<(), Refusal>>,
{
    if gate_outcome.under_lock {
        return Ok(());
    }
    let remaining_hard = gate_deadline.saturating_duration_since(now);
    if remaining_hard.is_zero() {
        return Err(popup_check_stop_refusal(pid, window_id, AxIpcStop::Timeout));
    }
    let window_has_sheets = target_may_have_sheets(
        gate_outcome.ax_target_exact,
        gate_outcome.focused_window,
        window_id,
    );
    run_popup(remaining_hard, window_has_sheets).await
}

/// The sheet the Open and Save Panel Service draws takes its keys in that
/// process.
fn press_in_panel(
    route: &PanelRoute,
    (pid, wid): (i32, u32),
    key: &str,
    modifiers: &[&str],
) -> anyhow::Result<()> {
    let sent = press_key_while(route.recipient, key, modifiers, || {
        route.holds(pid, Some(wid))
    })?;
    if !sent {
        return Err(Refusal::failed("the panel closed before the key was sent").into());
    }
    Ok(())
}

/// Nothing says whether the key arrived, unless the error is one that is known
/// to have come before it.
fn lost(error: anyhow::Error) -> Refusal {
    error
        .downcast()
        .unwrap_or_else(|error| Refusal::uncertain(error.to_string()))
}

fn is_paste_combo(modifiers: &[String], key: &str) -> bool {
    key.eq_ignore_ascii_case("v")
        && modifiers.iter().any(|m| {
            matches!(
                m.to_ascii_lowercase().as_str(),
                "cmd" | "command" | "meta" | "super"
            )
        })
}

fn started_steps(input: &Input<Native, Key>) -> Steps {
    let foreground = input.call.delivery.is_foreground();
    Steps::start("press_key", (input.pid, input.window_id), foreground)
}

/// What takes the key, proven, and what proving it already read.
pub(crate) struct KeyAim {
    window: Option<u32>,
    element_index: Option<usize>,
    element: Option<RetainedElement>,
    key: String,
    modifiers: Vec<String>,
    /// The menu item the combo stands for: background keys never reach a native app's menus
    /// (#7892).
    menu: Option<Equivalent>,
    /// The Open and Save Panel Service sheet that takes a foreground key in
    /// its own process: the HID queue only reaches the app that owns the frame.
    panel: Option<PanelRoute>,
    snapshot: ActionWindowSnapshot,
    /// The exact window as its app's key window.
    scope: Option<WindowKeyScope>,
    under_lock: bool,
    /// What the key is meant for when no element is named: the x,y, or else the last click.
    clicked: Option<Arc<ClickedField>>,
    steps: Steps,
    _cache_guard: InvalidateWindowCacheGuard,
}

type Act = Aimed<Native, Key, KeyAim>;

impl Native {
    pub(super) async fn send_key(&self, input: Input<Self, Key>) -> Sent {
        if input.desktop {
            return self.key_screen(input).await;
        }
        let (_, window, element) = self.target(&input)?;
        let (session, pid) = (input.call.session().map(str::to_owned), input.pid as i32);
        let usage = KeyUse::of(&input.action.key, &input.action.modifiers);
        let addressed = input.point.is_some() || element.is_some();
        let sent = self.send_window_key(input).await?;
        let (clicked, session) = (&self.state.clicked, session.as_deref());
        if addressed {
            clicked.addressed(session, pid, window, element.as_ref());
        } else if usage != KeyUse::Edits {
            clicked.clicked(session, pid, window, None);
        }
        Ok(sent)
    }

    async fn send_window_key(&self, input: Input<Self, Key>) -> Sent {
        let mut act = Aimed::prepare(self, input, Self::key_aim, Self::key_show).await?;
        // The menu route places focus after it makes the window key.
        if act.aim.menu.is_none() {
            act.aim.focus_point(self, &act.input).await?;
        }
        if let Attempt::Done(sent) = self.control_key(&mut act).await? {
            return Ok(sent);
        }
        act.deliver(self, Self::key_front, Self::bg_key, Self::fg_key)
            .await
    }

    async fn key_screen(&self, input: Input<Self, Key>) -> Result<DeliveryOutcome, Refusal> {
        let _cache_guard = InvalidateWindowCacheGuard::new();
        self.state.clicked.screen_used(input.call.session());
        let mut steps = started_steps(&input);
        position_desktop_keyboard_cursor(&self.state, &input.call).await;
        let (prompt, Key { key, modifiers, .. }) = (input.call.prompt, input.action);
        let started = Instant::now();
        skylight::invalidate_primed_key_windows();
        let pressed = run_input(move || {
            let modifiers: Vec<&str> = modifiers.iter().map(String::as_str).collect();
            press_key_global(prompt, &key, &modifiers)
        })
        .await;
        steps.add("deliver_ms", started);
        skylight::invalidate_primed_key_windows();
        apps::invalidate_frontmost_pid_cache();
        pressed?;
        Ok(DeliveryOutcome::untargeted(
            ActionTransport::MacosCgEventHid,
        ))
    }

    async fn key_aim(&self, input: &Input<Self, Key>) -> Result<KeyAim, Refusal> {
        let pid = input.pid as i32;
        let foreground = input.call.delivery.is_foreground();
        let allow_cached_window =
            !input.desktop && input.point.is_none() && !foreground && !input.action.locked;
        let _cache_guard = if allow_cached_window {
            InvalidateWindowCacheGuard::on_drop()
        } else {
            InvalidateWindowCacheGuard::new()
        };
        let (element_index, window, element) = self.target(input)?;
        validate_post_target(pid)?;
        let mut key = input.action.key.clone();
        let mut modifiers = input.action.modifiers.clone();
        // "+" is Shift with "=" on the US layout.
        if key == "+" || key == "plus" {
            key = "=".into();
            if !modifiers.iter().any(|m| m.eq_ignore_ascii_case("shift")) {
                modifiers.push("shift".into());
            }
        }
        // What is wrong with the call itself fails the same way whatever the
        // state of the target.
        if !modifiers.is_empty() && !(foreground && window.is_some()) && is_screen_sharing_pid(pid)
        {
            return Err(KeyForwarder::ScreenSharing.refusal());
        }
        let usage = KeyUse::of(&key, &modifiers);
        let session = input.call.session();
        let clicked = (element.is_none() && input.point.is_none() && usage != KeyUse::App)
            .then(|| self.state.clicked.get(session, pid, window))
            .flatten();
        let mut aim = KeyAim {
            window,
            element_index,
            element,
            key,
            modifiers,
            menu: None,
            panel: None,
            snapshot: ActionWindowSnapshot::default(),
            scope: None,
            under_lock: false,
            clicked,
            steps: started_steps(input),
            _cache_guard,
        };
        if allow_cached_window {
            // Fence-seeded `on_screen` serves `on_screen()` consumers (popup,
            // key-scope, and change-detector) without surfacing via
            // `cached_window_description()`, so `admit_from_with_budget` keeps
            // its observer-backed speculative verification path.
            if let Some(cached) = u32::try_from(pid)
                .ok()
                .and_then(crate::windows::cached_on_screen_for_observed_pid)
            {
                aim.snapshot.seed_on_screen(cached);
            }
        }
        if !foreground && !input.action.locked {
            let started = Instant::now();
            if let Some((window, combo)) = window.zip(Combo::parse(&aim.modifiers, &aim.key)) {
                // The lookup walks the app's menus.
                aim.snapshot.invalidate_after_mutation();
                aim.menu = equivalent::lookup(pid, window, combo).await;
            }
            aim.steps.add("menu_equiv_ms", started);
        }
        if aim.menu.is_none() {
            aim.prove(input).await?;
        }
        Ok(aim)
    }

    /// The focus click of a pixel target shows the cursor itself, and a menu
    /// command has no place of its own.
    async fn key_show(&self, Aimed { input, aim }: &Act) {
        if input.point.is_none() && aim.menu.is_none() {
            aim.place_cursor(self, input).await;
        }
    }

    /// The focus click already brought the window forward for its keys, and a
    /// panel takes them in its own process.
    fn key_front(&self, Aimed { input, aim }: &Act) -> Option<Front> {
        let window = aim
            .window
            .filter(|_| input.point.is_none() && aim.panel.is_none())?;
        Some(Front::Window {
            target: ForegroundTarget {
                owner_verified: true,
                ..ForegroundTarget::hid(input.pid as i32, window)
            },
            undo_others: true,
            windows: aim.snapshot.on_screen().clone(),
        })
    }
}

impl Native {
    async fn control_key(&self, Aimed { input, aim }: &mut Act) -> Result<Attempt, Refusal> {
        let Some((item, window_id)) = aim.menu.take().zip(aim.window) else {
            return Ok(Attempt::Fallback);
        };
        let _invalidate = InvalidateWindowCacheGuard::new();
        let started = Instant::now();
        let subject = Subject {
            os: self,
            call: &input.call,
            pid: input.pid as i32,
            window_id,
            point: input.point,
            element: aim.element.as_ref(),
            element_index: aim.element_index,
            clicked: aim.clicked.clone(),
        };
        let ran = equivalent::run(item, subject).await;
        aim.steps.add("menu_equiv_ms", started);
        apps::invalidate_frontmost_pid_cache();
        match ran? {
            Ran::Menu(sent) => return Ok(Attempt::Done(*sent)),
            Ran::Keys(scope) => aim.scope = scope,
        }
        aim.snapshot.invalidate_after_mutation();
        aim.prove(input).await?;
        if input.point.is_some() {
            aim.focus_point(self, input).await?;
        } else {
            aim.place_cursor(self, input).await;
        }
        Ok(Attempt::Fallback)
    }

    async fn bg_key(&self, Aimed { input, mut aim }: Act) -> Result<DeliveryOutcome, Refusal> {
        let sent = aim.press_in_scope(&input).await;
        aim.release_scope().await;
        sent
    }

    /// A real key pair: Chromium may drop events addressed to the process. Activation can replace
    /// the first responder, so the focus is confirmed with the window held.
    fn fg_key(
        &self,
        front: &Guard,
        Aimed { input, aim }: &Act,
    ) -> Result<DeliveryOutcome, Refusal> {
        let _invalidate = InvalidateWindowCacheGuard::new();
        let (pid, prompt) = (input.pid as i32, input.call.prompt);
        let element = aim.element.as_ref().map(RetainedElement::as_ptr);
        let modifiers: Vec<&str> = aim.modifiers.iter().map(String::as_str).collect();
        let meant = Meant {
            pid,
            window: aim.window,
            element,
            clicked: aim.clicked.as_deref(),
        };
        // The oracle reads the field that gets the key.
        meant.settle()?;
        let met = Cell::new(false);
        let confirmed = dispatch_with_ax_oracle(pid, aim.window, element, None, || {
            front.send(|| {
                met.set(meant.settle()?);
                press_key_bare_global(prompt, pid, &aim.key, &modifiers)
            })
        });
        let confirmed = confirmed.map_err(lost)? && met.get();
        Ok(pressed(confirmed, input.call.delivery, false))
    }
}

/// What one key is meant for.
struct Meant<'a> {
    pid: i32,
    window: Option<u32>,
    element: Option<usize>,
    clicked: Option<&'a ClickedField>,
}

impl Meant<'_> {
    /// Prove right before the key that it goes there. `false`: it may act on another control, so
    /// what that shows confirms nothing.
    fn settle(&self) -> Result<bool, Refusal> {
        let (pid, element) = (self.pid, self.element);
        ax_actions::with_confirmed_key_focus(
            pid,
            element,
            ax_actions::focus_element,
            |target| ax_actions::element_has_keyboard_focus(pid, target),
            || Ok(()),
        )
        .map_err(lost)?;
        self.clicked.map_or(Ok(true), |clicked| {
            let focus = clicked.settle(pid, self.window)?;
            Ok(clicked.is_met_by(focus))
        })
    }
}

impl KeyAim {
    /// An arrow, Space or Return on a closed popup button opens its menu, and
    /// in a window another app covers that raises the window above the user's.
    /// Run after the background gate so unresponsive apps fail once,
    /// locked-screen presses skip AX probing, both steps share one
    /// `gate::HARD_DEADLINE` budget, and `popup_check` skips scanning
    /// `AXChildren` when the gate confirmed an exact sheet-free window.
    async fn refuse_covered_popup(
        &mut self,
        input: &Input<Native, Key>,
        wid: u32,
        gate_outcome: SnapshotGateOutcome,
        gate_started: Instant,
    ) -> Result<(), Refusal> {
        let modifiers: Vec<&str> = self.modifiers.iter().map(String::as_str).collect();
        let foreground = input.call.delivery.is_foreground();
        if !should_run_popup_check(
            foreground,
            gate_outcome.under_lock,
            input.point.is_some(),
            &self.key,
            &modifiers,
        ) {
            return Ok(());
        }
        let started = Instant::now();
        let coop_deadline = gate_started + gate::COOPERATIVE_BUDGET;
        let gate_deadline = gate_started + gate::HARD_DEADLINE;
        let pid = input.pid as i32;
        let index = self.element_index;
        let target = self.element.clone();
        let snapshot = &mut self.snapshot;
        let doing = format!("pressing \"{}\"", input.action.key);
        let ws_ms = Arc::new(AtomicU64::new(u64::MAX));
        let ax_ms = Arc::new(AtomicU64::new(0));
        let ws_ms_worker = Arc::clone(&ws_ms);
        let ax_ms_worker = Arc::clone(&ax_ms);
        let checked = run_after_gate_popup_check_with(
            pid,
            wid,
            gate_outcome,
            gate_deadline,
            started,
            |remaining_hard, window_has_sheets| async move {
                if started >= coop_deadline {
                    ws_ms_worker.store(0, Ordering::Release);
                    return Err(gate::stalled_refusal(pid, wid, Stalled::WindowServer));
                }
                let mut windows = std::mem::take(snapshot.on_screen_mut());
                let outcome = gate::within(remaining_hard, move |probe| {
                    // Keep `target` owned inside the worker until exit so a
                    // hard timeout cannot drop the `AXUIElementRef` under an
                    // in-flight IPC.
                    let _keep_target = &target;
                    probe
                        .phase
                        .store(GATE_PHASE_WINDOWSERVER, Ordering::Release);
                    windows.clear_if_stale_for_snapshot(desktop().snapshot());
                    let cancel = &probe.cancel;
                    let ws_timed_out = Cell::new(false);
                    let ax_started: Cell<Option<Instant>> = Cell::new(None);
                    // Preserve `gate::COOPERATIVE_MARGIN` between the AX probe
                    // deadline and the outer hard timer so a WindowServer-slowed
                    // popup check stops cleanly as `windowserver_busy`.
                    let mut ops = LivePopupCheckOps {
                        pid,
                        deadline: coop_deadline,
                        cancel,
                        would_raise: true,
                    };
                    let result = run_popup_worker_with(
                        pid,
                        wid,
                        index,
                        window_has_sheets,
                        &doing,
                        || {
                            let ws_t0 = Instant::now();
                            let raises = match menu_would_raise_within(
                                pid,
                                wid,
                                None,
                                &mut windows,
                                coop_deadline,
                            ) {
                                Bounded::Ready(raises) => raises,
                                Bounded::TimedOut => {
                                    ws_timed_out.set(true);
                                    true
                                }
                            };
                            ws_ms_worker
                                .store(ws_t0.elapsed().as_millis() as u64, Ordering::Release);
                            raises
                        },
                        || {
                            ws_timed_out.get()
                                || cancel.load(Ordering::Acquire)
                                || Instant::now() >= coop_deadline
                        },
                        || {
                            ax_ms_worker.store(u64::MAX, Ordering::Release);
                            ax_started.set(Some(Instant::now()));
                            probe.phase.store(GATE_PHASE_AX, Ordering::Release);
                            let before = desktop().snapshot();
                            let observer = u32::try_from(pid)
                                .ok()
                                .and_then(active_focused_element_observer_state);
                            let explicit = target.as_ref().and_then(|guard| unsafe {
                                Ax::retain(guard.as_ptr() as AXUIElementRef)
                            });
                            (explicit, (before.connected, before.epoch, observer))
                        },
                        &mut ops,
                    );
                    if let Some(ax_t0) = ax_started.get() {
                        ax_ms_worker.store(ax_t0.elapsed().as_millis() as u64, Ordering::Release);
                    }
                    match result {
                        Ok((checked, stamp_state)) => {
                            let cached = stamp_state.and_then(|(connected, epoch, focus_obs)| {
                                build_cached_focused_observation(
                                    pid,
                                    connected,
                                    epoch,
                                    focus_obs,
                                    checked.observed,
                                )
                            });
                            Ok((checked.refusal, windows, cached))
                        }
                        Err(stop) => {
                            if stop == PopupWorkerStop::Ax(AxIpcStop::AppUnresponsive) {
                                probe.unresponsive.store(true, Ordering::Release);
                            }
                            Err(stop)
                        }
                    }
                })
                .await;
                apply_popup_check_outcome(snapshot, pid, wid, outcome)
            },
        )
        .await;
        let total_ms = started.elapsed().as_millis() as u64;
        let recorded_ws = ws_ms.load(Ordering::Acquire);
        let final_ws = if recorded_ws == u64::MAX {
            total_ms
        } else {
            recorded_ws
        };
        let recorded_ax = ax_ms.load(Ordering::Acquire);
        let final_ax = if recorded_ax == u64::MAX {
            total_ms.saturating_sub(final_ws)
        } else {
            recorded_ax
        };
        self.steps.put("popup_ws_ms", final_ws);
        self.steps.put("popup_ax_ms", final_ax);
        self.steps.put("popup_check_ms", total_ms);
        checked
    }

    /// Prove the exact window before anything goes out, the focus click of a pixel target included:
    /// a key is addressed to the process. In the foreground only the window's owner is checked.
    async fn prove(&mut self, input: &Input<Native, Key>) -> Result<(), Refusal> {
        let pid = input.pid as i32;
        let foreground = input.call.delivery.is_foreground();
        let Some(wid) = self.window else {
            let lacks_window = foreground && input.point.is_none();
            return if lacks_window {
                Err(needs_window())
            } else {
                Ok(())
            };
        };
        if foreground {
            if input.point.is_none() {
                self.snapshot.on_screen_mut().clear();
                let owned = spawn_blocking(move || {
                    skylight::check_window_owner(pid, wid)?;
                    Ok::<_, Refusal>(PanelRoute::find(pid, Some(wid), true))
                });
                self.panel = owned.await.map_err(Refusal::task)??;
            }
            return Ok(());
        }
        let unaddressed = input.point.is_none() && self.element_index.is_none();
        if unaddressed && is_paste_combo(&self.modifiers, &self.key) {
            self.snapshot.on_screen_mut().clear();
            let chrome = spawn_blocking(move || {
                is_browser_pid(pid) && window_focus_is_browser_chrome_field(pid, wid)
            });
            if chrome.await.unwrap_or(false) {
                return Err(Refusal::background(
                    "the browser's own address or search bar has the focus, not a page field",
                )
                .reason("paste_target_is_browser_chrome"));
            }
        }
        let gate_started = Instant::now();
        let asked = Asked {
            pid,
            window_id: wid,
            action: window_keyboard_action(BackgroundAction::GenericKey),
            locked_input: input.action.locked,
            allow_cached_window: !foreground && input.point.is_none() && !input.action.locked,
        };
        self.snapshot.invalidate_on_screen_if_epoch_changed();
        let element = self.element.as_ref().map(RetainedElement::as_ptr);
        let gate_outcome = asked
            .admit_from_with_budget(&mut self.snapshot, element, gate_started, &mut self.steps)
            .await?;
        self.under_lock = gate_outcome.under_lock;
        self.refuse_covered_popup(input, wid, gate_outcome, gate_started)
            .await?;
        if self.scope.is_none() && !self.under_lock {
            self.snapshot.invalidate_on_screen_if_epoch_changed();
            let on_screen = self.snapshot.on_screen();
            let hints = KeyScopeHints {
                focused_window: self.snapshot.cached_focused_window_with_epoch(),
                focused_element_window: self
                    .snapshot
                    .cached_focused_element_window_with_stamp(pid, wid),
                on_screen: on_screen.as_deref().is_some().then(|| on_screen.clone()),
            };
            let started = Instant::now();
            self.scope = acquire_key_scope(pid, Some(wid), false, hints).await?;
            self.steps.add("key_scope_ms", started);
        }
        if self
            .scope
            .as_ref()
            .is_some_and(WindowKeyScope::mutated_focus)
        {
            crate::windows::invalidate_window_description_cache();
            self.snapshot.clear_focus_after_scope_mutation();
            if let Some((focused, epoch)) = self
                .scope
                .as_ref()
                .and_then(WindowKeyScope::confirmed_focused_window)
            {
                self.snapshot.seed_focused_window(Some(focused), epoch);
            }
        }
        if self.under_lock && input.point.is_some() {
            return Err(locked_pixel_refusal(pid, wid));
        }
        Ok(())
    }

    /// Click the pixel for its focus, then the key goes to the focused element
    /// on the plain background path: the click has done any fronting.
    async fn focus_point(
        &mut self,
        os: &Native,
        input: &Input<Native, Key>,
    ) -> Result<(), Refusal> {
        let Some(click) = input.focus_click(self.window.map(u64::from)) else {
            return Ok(());
        };
        crate::windows::invalidate_window_description_cache();
        self.snapshot.invalidate_after_mutation();
        let focused = focus_by_pixel(os, click, input.call.delivery.is_foreground(), None).await;
        if focused.is_err() {
            self.release_scope().await;
        }
        self.clicked = Some(focused?.1);
        Ok(())
    }

    /// Show a named session's cursor on the element, at its remembered place,
    /// or in the middle of the window.
    async fn place_cursor(&self, os: &Native, input: &Input<Native, Key>) {
        let window = self
            .window
            .and_then(|wid| self.snapshot.cached_window_description(wid));
        position_keyboard_cursor_with_bounds(
            &os.state,
            &input.call,
            self.window,
            self.element.as_ref(),
            window.map(|window| window.bounds.clone()),
        )
        .await;
    }

    /// Hand the key window back off the runtime.
    async fn release_scope(&mut self) {
        if let Some(scope) = self.scope.take() {
            let _invalidate = InvalidateWindowCacheGuard::new();
            let started = Instant::now();
            scope.release_async().await;
            self.steps.add("key_scope_drop_ms", started);
        }
    }

    async fn press_in_scope(
        &mut self,
        input: &Input<Native, Key>,
    ) -> Result<DeliveryOutcome, Refusal> {
        let (pid, mode) = (input.pid as i32, input.call.delivery);
        let foreground = mode.is_foreground();
        let (window, under_lock, locked) = (self.window, self.under_lock, input.action.locked);
        // Return on a search box opens a results popover, and a menu shortcut
        // opens windows. Both reads ask WindowServer.
        let started = Instant::now();
        let mut snapshot = std::mem::take(&mut self.snapshot);
        let watched = spawn_blocking(move || {
            snapshot.invalidate_on_screen_if_epoch_changed();
            let prior_front = snapshot.prior_front();
            let watch =
                WindowChangeDetector::snapshot_with_windows(prior_front, snapshot.on_screen_mut());
            (snapshot, prior_front, watch)
        });
        let watched = watched.await;
        self.steps.add("watch_snap_ms", started);
        let (snapshot, prior_front, watch) = watched.map_err(Refusal::task)?;
        let on_screen = snapshot.on_screen().clone();
        let clicked = self.clicked.take();
        let reuse = !foreground
            && input.point.is_none()
            && !under_lock
            && self.element.is_none()
            && clicked.is_none();
        let seen = window.filter(|_| reuse);
        let seen_window = seen.and_then(|_| snapshot.cached_focused_window_with_epoch());
        let seen_element =
            seen.and_then(|wid| snapshot.cached_focused_element_in_window_with_stamp(pid, wid));
        let (element, panel) = (self.element.take(), self.panel.take());
        let (key, modifiers) = (self.key.clone(), self.modifiers.clone());
        let press = move || {
            let element = element.as_ref().map(RetainedElement::as_ptr);
            let modifiers: Vec<&str> = modifiers.iter().map(String::as_str).collect();
            if let Some((route, wid)) = panel.zip(window) {
                return dispatch_with_ax_oracle(pid, window, element, None, || {
                    press_in_panel(&route, (pid, wid), &key, &modifiers)
                });
            }
            // locked_input under a lock: the key alone, only while the gate
            // still holds, with nothing read back.
            if let Some(wid) = window.filter(|_| under_lock) {
                let may_send = || locked_keys_may_send(pid, wid);
                let sent = press_key_while(pid, &key, &modifiers, may_send)?;
                if !sent {
                    return Err(Refusal::failed(LOCKED_KEYS_STOPPED).into());
                }
                return Ok(false);
            }
            let meant = Meant {
                pid,
                window,
                element,
                clicked: clicked.as_deref(),
            };
            // The oracle reads the field that gets the key.
            if clicked.is_some() {
                meant.settle()?;
            }
            // What was read of the focus counts only if nothing moved since.
            let now = desktop().snapshot();
            let observer = u32::try_from(pid)
                .ok()
                .and_then(active_focused_element_observer_state);
            let seen_element = seen_element.and_then(|(element, stamp)| {
                stamp
                    .matches(pid, now.connected, now.epoch, observer)
                    .then_some(element)
            });
            let seen_window = seen_window
                .and_then(|(seen, epoch)| (now.connected && now.epoch == epoch).then_some(seen));
            let met = Cell::new(false);
            let confirmed = dispatch_with_ax_oracle(pid, window, element, seen_element, || {
                met.set(meant.settle()?);
                let Some(wid) = window.filter(|_| !foreground && !locked) else {
                    return press_key(pid, &key, &modifiers);
                };
                match PanelRoute::find_with_focused(pid, window, true, seen_window) {
                    Some(route) => press_in_panel(&route, (pid, wid), &key, &modifiers),
                    None => press_key_direct(pid, &key, &modifiers),
                }
            })?;
            Ok(confirmed && met.get())
        };
        let (pressed_key, changes, guarded) = run_guarded_with_snapshot(
            (!foreground).then_some(pid),
            prior_front,
            "press_key.CGEvent",
            watch,
            on_screen,
            press,
        )
        .await;
        self.steps.put("deliver_ms", guarded.deliver_ms);
        self.steps.put("watch_detect_ms", guarded.watch_detect_ms);

        let confirmed = pressed_key.map_err(lost)?;
        let mut chromium = false;
        if !foreground && !confirmed && !under_lock {
            let started = Instant::now();
            let embedder = spawn_blocking(move || is_chromium_embedder(pid));
            chromium = embedder.await.unwrap_or(false);
            self.steps.add("chromium_check_ms", started);
        }
        let sent = pressed(confirmed, mode, chromium);
        Ok(changes.after(sent.noted(under_lock.then_some(notes::SCREEN_LOCKED))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[test]
    fn paste_combo_detection() {
        let m = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(is_paste_combo(&m(&["cmd"]), "v"));
        assert!(is_paste_combo(&m(&["Command", "shift"]), "V"));
        assert!(!is_paste_combo(&m(&["ctrl"]), "v"));
        assert!(!is_paste_combo(&m(&["cmd"]), "c"));
    }

    /// Each focus write is read back, and nothing goes out before it holds.
    #[test]
    fn a_key_goes_out_only_after_its_element_holds_the_focus() {
        let run = |target, holds_at: usize| {
            let events = RefCell::new(String::new());
            let checks = Cell::new(0);
            let sent = ax_actions::with_confirmed_key_focus(
                0,
                target,
                |_| {
                    events.borrow_mut().push('f');
                    Ok(())
                },
                |_| {
                    checks.set(checks.get() + 1);
                    checks.get() >= holds_at
                },
                || {
                    events.borrow_mut().push('k');
                    Ok(())
                },
            );
            (sent.is_ok(), events.into_inner())
        };
        assert_eq!(run(None, 1), (true, "k".into()));
        assert_eq!(run(Some(42), 1), (true, "fk".into()));
        assert_eq!(run(Some(42), 2), (true, "ffk".into()));
        let (sent, events) = run(Some(42), usize::MAX);
        assert!(!sent && !events.contains('k'), "{events}");
    }

    #[test]
    fn only_a_background_key_to_a_chromium_app_recommends_foreground() {
        let escalation = |confirmed, mode, chromium| {
            let sent = pressed(confirmed, mode, chromium);
            sent.record.escalation.map(|to| to.kind)
        };
        let background = DeliveryMode::BackgroundPreferred;
        let foreground = Some(EscalationKind::RetryWithForegroundDelivery);
        assert_eq!(escalation(false, background, true), foreground);
        assert_eq!(escalation(false, background, false), None);
        assert_eq!(escalation(false, DeliveryMode::Foreground, false), None);
    }

    #[test]
    fn keys_that_open_a_popup_menu_are_checked_only_in_the_background() {
        for key in ["down", "up", "space", " ", "return", "enter", "ArrowDown"] {
            assert!(key_may_open_background_popup(false, false, key, &[]));
            // Foreground stays the caller's explicit choice, and the pixel
            // form's focus click is gated on its own.
            assert!(!key_may_open_background_popup(true, false, key, &[]));
            assert!(!key_may_open_background_popup(false, true, key, &[]));
        }
        // Letters type-select an item without opening the menu.
        for key in ["o", "1", "tab", "escape", "left"] {
            let opens = key_may_open_background_popup(false, false, key, &[]);
            assert!(!opens, "{key}");
        }
        assert!(!key_may_open_background_popup(
            false,
            false,
            "down",
            &["cmd"]
        ));
    }

    /// The web check runs once when definite. An incomplete walk cannot
    /// establish native evidence until it reaches the window.
    #[test]
    fn the_oracle_trusts_only_a_native_value_that_changed() {
        use WebAreaClassification::{Incomplete, NonWebContent, WebContent};
        // Classifications by check, and the read at which the value changes.
        let wait = AxWait::arm(0, &[]);
        let run = |areas: &[WebAreaClassification], changes_at: usize| {
            let (checks, reads) = (Cell::new(0), Cell::new(0));
            let changed = dispatch_with_ax_oracle_with(
                || Some(7usize),
                |_| {
                    let area = areas[checks.get().min(areas.len() - 1)];
                    checks.set(checks.get() + 1);
                    area
                },
                |element, _| {
                    assert_eq!(*element, 7);
                    reads.set(reads.get() + 1);
                    let value = if reads.get() > changes_at {
                        "after"
                    } else {
                        "before"
                    };
                    Some(State {
                        window: 1,
                        role: "AXTextField".into(),
                        value: Some(value.into()),
                        ..Default::default()
                    })
                },
                || Ok(()),
                &wait,
            );
            (changed.unwrap(), checks.get(), reads.get())
        };
        assert_eq!(run(&[NonWebContent], 1), (true, 1, 2));
        assert_eq!(run(&[NonWebContent], 2), (true, 1, 3));
        assert_eq!(run(&[NonWebContent], 99), (false, 1, 3));
        assert_eq!(run(&[WebContent], 1), (false, 1, 0));
        assert_eq!(run(&[Incomplete], 1), (false, 3, 1));
        assert_eq!(run(&[Incomplete, Incomplete, WebContent], 1), (false, 3, 1));
        assert_eq!(run(&[Incomplete, NonWebContent], 1), (true, 2, 2));
        // Nothing focused: the key goes out, and nothing is read.
        let unfocused = dispatch_with_ax_oracle_with::<usize, u32>(
            || None,
            |_| panic!("not read"),
            |_, _| panic!("not read"),
            || Ok(()),
            &wait,
        );
        assert!(!unfocused.unwrap());
    }

    #[test]
    fn a_ticking_scrubber_cannot_confirm_background_space_in_chromium() {
        use WebAreaClassification::{Incomplete, NonWebContent, WebContent};
        for area in [WebContent, Incomplete, NonWebContent] {
            let posted = Cell::new(false);
            let confirmed = dispatch_with_ax_oracle_with(
                || Some(7),
                |_| area,
                |_, _| {
                    Some(State {
                        window: 1,
                        role: "AXSlider".into(),
                        value: Some(if posted.get() { "12.2" } else { "12.1" }.into()),
                        ..Default::default()
                    })
                },
                || {
                    posted.set(true);
                    Ok(())
                },
                &AxWait::arm(0, &[]),
            )
            .unwrap();
            assert!(posted.get());
            let result = pressed(confirmed, DeliveryMode::BackgroundPreferred, true).record;
            assert_eq!(
                result.effect,
                cua_driver_core::action_record::ActionEffect::Unverifiable
            );
            assert!(result.public_result().unwrap().evidence.is_none());
            assert_eq!(
                result.escalation.unwrap().kind,
                EscalationKind::RetryWithForegroundDelivery
            );
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct FakeAxNode {
        id: u32,
        role: Option<&'static str>,
        window: Option<Box<FakeAxNode>>,
        window_id: Option<u32>,
        owning_window_id: Option<AxWindowId>,
        has_sheet_child: bool,
        nearest_ancestor: Option<AxWindowId>,
        value: &'static str,
        label: &'static str,
    }

    impl FakeAxNode {
        fn window(id: u32, wid: u32) -> Self {
            Self {
                id,
                role: Some("AXWindow"),
                window: None,
                window_id: Some(wid),
                owning_window_id: Some(AxWindowId::window(wid)),
                has_sheet_child: false,
                nearest_ancestor: None,
                value: "",
                label: "",
            }
        }

        fn element(id: u32, role: &'static str, window: FakeAxNode) -> Self {
            Self {
                id,
                role: Some(role),
                window: Some(Box::new(window)),
                window_id: None,
                owning_window_id: None,
                has_sheet_child: false,
                nearest_ancestor: None,
                value: "",
                label: "",
            }
        }
    }

    struct FakePopupOps {
        focused: Result<FocusedProbe<FakeAxNode>, AxIpcStop>,
        role_and_window_err: Option<AxIpcStop>,
        owning_window_id_err: Option<AxIpcStop>,
        sheet_child_err: Option<AxIpcStop>,
        nearest_ancestor_err: Option<AxIpcStop>,
        menu_open: Result<bool, AxIpcStop>,
        would_raise: bool,
        page_drawn: bool,
        probe_focused_calls: usize,
        read_role_calls: usize,
        role_and_window_calls: usize,
        window_id_calls: usize,
        owning_window_id_calls: usize,
        sheet_child_calls: usize,
        nearest_ancestor_calls: usize,
        menu_open_calls: usize,
        menu_would_raise_calls: usize,
        page_drawn_calls: usize,
    }

    impl FakePopupOps {
        fn new(focused: Result<FocusedProbe<FakeAxNode>, AxIpcStop>) -> Self {
            Self {
                focused,
                role_and_window_err: None,
                owning_window_id_err: None,
                sheet_child_err: None,
                nearest_ancestor_err: None,
                menu_open: Ok(false),
                would_raise: true,
                page_drawn: false,
                probe_focused_calls: 0,
                read_role_calls: 0,
                role_and_window_calls: 0,
                window_id_calls: 0,
                owning_window_id_calls: 0,
                sheet_child_calls: 0,
                nearest_ancestor_calls: 0,
                menu_open_calls: 0,
                menu_would_raise_calls: 0,
                page_drawn_calls: 0,
            }
        }
    }

    impl PopupCheckOps for FakePopupOps {
        type Element = FakeAxNode;

        fn probe_focused(&mut self) -> Result<FocusedProbe<Self::Element>, AxIpcStop> {
            self.probe_focused_calls += 1;
            self.focused.clone()
        }

        fn read_role(&mut self, element: &Self::Element) -> Result<Option<String>, AxIpcStop> {
            self.read_role_calls += 1;
            Ok(element.role.map(str::to_owned))
        }

        fn read_role_and_window(
            &mut self,
            element: &Self::Element,
        ) -> Result<(Option<String>, Option<Self::Element>), AxIpcStop> {
            self.role_and_window_calls += 1;
            if let Some(err) = self.role_and_window_err {
                return Err(err);
            }
            Ok((
                element.role.map(str::to_owned),
                element.window.as_deref().cloned(),
            ))
        }

        fn window_id(&mut self, window: &Self::Element) -> Result<Option<u32>, AxIpcStop> {
            self.window_id_calls += 1;
            Ok(window.window_id)
        }

        fn owning_window_id(
            &mut self,
            window: &Self::Element,
        ) -> Result<Option<AxWindowId>, AxIpcStop> {
            self.owning_window_id_calls += 1;
            if let Some(err) = self.owning_window_id_err {
                return Err(err);
            }
            Ok(window.owning_window_id)
        }

        fn window_has_sheet_child(&mut self, window: &Self::Element) -> Result<bool, AxIpcStop> {
            self.sheet_child_calls += 1;
            if let Some(err) = self.sheet_child_err {
                return Err(err);
            }
            Ok(window.has_sheet_child)
        }

        fn nearest_window_ancestor(
            &mut self,
            element: &Self::Element,
        ) -> Result<Option<AxWindowId>, AxIpcStop> {
            self.nearest_ancestor_calls += 1;
            if let Some(err) = self.nearest_ancestor_err {
                return Err(err);
            }
            Ok(element.nearest_ancestor)
        }

        fn popup_menu_is_open(&mut self, _element: &Self::Element) -> Result<bool, AxIpcStop> {
            self.menu_open_calls += 1;
            self.menu_open
        }

        fn menu_would_raise(&mut self) -> bool {
            self.menu_would_raise_calls += 1;
            self.would_raise
        }

        fn is_page_drawn_dropdown(&mut self, _element: &Self::Element) -> bool {
            self.page_drawn_calls += 1;
            self.page_drawn
        }

        fn read_popup_details(&mut self, element: &Self::Element) -> PopupElementDetails {
            PopupElementDetails {
                current: element.value.to_owned(),
                label: element.label.to_owned(),
            }
        }
    }

    #[test]
    fn popup_check_short_circuits_non_popup_without_reading_children() {
        let win = FakeAxNode::window(1, 7);
        let web_area = FakeAxNode::element(2, "AXWebArea", win.clone());
        let mut ops = FakePopupOps::new(Ok(FocusedProbe::Element(web_area.clone())));
        let result =
            popup_key_refusal_with(42, 7, None, None, false, "pressing \"space\"", &mut ops)
                .expect("ok");
        assert!(result.refusal.is_none());
        assert_eq!(ops.probe_focused_calls, 1);
        assert_eq!(ops.role_and_window_calls, 1);
        assert_eq!(ops.sheet_child_calls, 0);
        assert_eq!(ops.menu_open_calls, 0);
        assert_eq!(ops.menu_would_raise_calls, 0);
        assert_eq!(ops.page_drawn_calls, 0);
        assert_eq!(
            result.observed,
            Some(PopupCheckObservation {
                in_window: Some(web_area),
                element_window: Some(7),
            })
        );

        // Even when `window_has_sheets == true`, a non-popup skips `AXChildren`.
        let field = FakeAxNode::element(3, "AXTextField", win.clone());
        let mut ops = FakePopupOps::new(Ok(FocusedProbe::Element(field.clone())));
        let result =
            popup_key_refusal_with(42, 7, None, None, true, "pressing \"space\"", &mut ops)
                .expect("ok");
        assert!(result.refusal.is_none());
        assert_eq!(ops.sheet_child_calls, 0);
        assert_eq!(ops.menu_open_calls, 0);
        assert_eq!(
            result.observed,
            Some(PopupCheckObservation {
                in_window: Some(field.clone()),
                element_window: Some(7),
            })
        );

        // When targeting a sheet (9) while `AXWindow` reports parent (7) on a
        // non-popup, leave `observed` empty instead of caching `in_window = None`.
        let mut ops = FakePopupOps::new(Ok(FocusedProbe::Element(field)));
        let result =
            popup_key_refusal_with(42, 9, None, None, true, "pressing \"space\"", &mut ops)
                .expect("ok");
        assert!(result.refusal.is_none());
        assert_eq!(ops.sheet_child_calls, 0);
        assert_eq!(result.observed, None);
    }

    #[test]
    fn popup_check_refuses_closed_popup_and_preserves_sheet_and_dropdown_parity() {
        use cua_driver_core::os::RefusalCode;

        let win = FakeAxNode::window(1, 7);
        let mut popup = FakeAxNode::element(2, "AXPopUpButton", win);
        popup.value = "Low";
        popup.label = "Priority";

        // Covered target window + closed AXPopUpButton + sheet-free -> refuses with 0 AXChildren reads.
        let mut ops = FakePopupOps::new(Ok(FocusedProbe::Element(popup.clone())));
        let result =
            popup_key_refusal_with(42, 7, None, None, false, "pressing \"down\"", &mut ops)
                .expect("ok");
        let refusal = result.refusal.expect("must refuse closed popup");
        let fault = refusal.fault().expect("must be fault");
        assert_eq!(fault.code, RefusalCode::BackgroundUnavailable);
        assert_eq!(fault.reason, Some("popup_menu_would_raise_window"));
        assert!(refusal.to_string().contains("which reads \"Low\""));
        assert_eq!(ops.sheet_child_calls, 0);
        assert_eq!(ops.owning_window_id_calls, 0);

        // Already open popup -> allowed.
        let mut ops = FakePopupOps::new(Ok(FocusedProbe::Element(popup.clone())));
        ops.menu_open = Ok(true);
        assert!(
            popup_key_refusal_with(42, 7, None, None, false, "pressing \"down\"", &mut ops)
                .expect("ok")
                .refusal
                .is_none()
        );

        // Uncovered window (`menu_would_raise == false`) -> allowed.
        let mut ops = FakePopupOps::new(Ok(FocusedProbe::Element(popup.clone())));
        ops.would_raise = false;
        assert!(
            popup_key_refusal_with(42, 7, None, None, false, "pressing \"down\"", &mut ops)
                .expect("ok")
                .refusal
                .is_none()
        );

        // Chromium page-drawn dropdown (`aria-haspopup`) -> allowed.
        let mut ops = FakePopupOps::new(Ok(FocusedProbe::Element(popup.clone())));
        ops.page_drawn = true;
        assert!(
            popup_key_refusal_with(42, 7, None, None, false, "pressing \"down\"", &mut ops)
                .expect("ok")
                .refusal
                .is_none()
        );

        // Explicit element_token skips `probe_focused` and does not emit an observation.
        let mut ops = FakePopupOps::new(Err(AxIpcStop::AppUnresponsive));
        let explicit_res = popup_key_refusal_with(
            42,
            7,
            Some(3),
            Some(popup),
            false,
            "pressing \"return\"",
            &mut ops,
        )
        .expect("ok");
        assert_eq!(ops.probe_focused_calls, 0);
        assert!(explicit_res.observed.is_none());
        let refusal = explicit_res.refusal.expect("must refuse explicit popup");
        assert!(refusal
            .to_string()
            .contains("[3] AXPopUpButton \"Priority\""));

        // Sibling window popup -> allowed without reading `AXChildren`.
        let sibling_win = FakeAxNode::window(10, 99);
        let sibling_popup = FakeAxNode::element(11, "AXPopUpButton", sibling_win);
        let mut ops = FakePopupOps::new(Ok(FocusedProbe::Element(sibling_popup)));
        let res = popup_key_refusal_with(42, 7, None, None, false, "pressing \"space\"", &mut ops)
            .expect("ok");
        assert!(res.refusal.is_none());
        assert_eq!(ops.sheet_child_calls, 0);
        assert_eq!(res.observed.unwrap().element_window, Some(99));

        // Popup whose `AXWindow` is itself an `AXSheet` attached to target window 7 -> refuses.
        let sheet_win = FakeAxNode {
            id: 20,
            role: Some("AXSheet"),
            window: None,
            window_id: Some(200),
            owning_window_id: Some(AxWindowId::sheet(200, 7)),
            has_sheet_child: false,
            nearest_ancestor: None,
            value: "",
            label: "",
        };
        let sheet_popup = FakeAxNode::element(21, "AXPopUpButton", sheet_win);
        let mut ops = FakePopupOps::new(Ok(FocusedProbe::Element(sheet_popup)));
        let res = popup_key_refusal_with(42, 7, None, None, false, "pressing \"space\"", &mut ops)
            .expect("ok");
        assert!(res.refusal.is_some());
        assert_eq!(ops.sheet_child_calls, 0);
        assert_eq!(ops.owning_window_id_calls, 1);

        // Popup with `AXWindow = None` falls back to `nearest_window_ancestor`;
        // when unresolved it neither refuses nor poisons `observed` with `None`.
        let mut windowless = FakeAxNode {
            id: 30,
            role: Some("AXPopUpButton"),
            window: None,
            window_id: None,
            owning_window_id: None,
            has_sheet_child: false,
            nearest_ancestor: Some(AxWindowId::sheet(200, 7)),
            value: "",
            label: "Save As",
        };
        let mut ops = FakePopupOps::new(Ok(FocusedProbe::Element(windowless.clone())));
        let res = popup_key_refusal_with(42, 7, None, None, false, "pressing \"space\"", &mut ops)
            .expect("ok");
        assert!(res.refusal.is_some());
        assert_eq!(ops.nearest_ancestor_calls, 1);

        windowless.nearest_ancestor = None;
        let mut ops = FakePopupOps::new(Ok(FocusedProbe::Element(windowless)));
        let res = popup_key_refusal_with(42, 7, None, None, false, "pressing \"space\"", &mut ops)
            .expect("ok");
        assert!(res.refusal.is_none());
        assert_eq!(res.observed, None);
    }

    #[test]
    fn popup_check_sheet_flag_controls_children_walk_and_sheet_safety() {
        // Parent window 7 hosts attached sheet 200. AppKit reports `AXWindow` as 7.
        let mut parent = FakeAxNode::window(1, 7);
        parent.has_sheet_child = true;
        let mut popup_in_sheet = FakeAxNode::element(2, "AXPopUpButton", parent.clone());
        popup_in_sheet.nearest_ancestor = Some(AxWindowId::sheet(200, 7));

        // Targeting sheet 200 with `window_has_sheets = true` walks children and refuses.
        let mut ops = FakePopupOps::new(Ok(FocusedProbe::Element(popup_in_sheet.clone())));
        let res = popup_key_refusal_with(42, 200, None, None, true, "pressing \"space\"", &mut ops)
            .expect("ok");
        assert!(res.refusal.is_some());
        assert_eq!(ops.sheet_child_calls, 1);
        assert_eq!(ops.nearest_ancestor_calls, 1);
        assert_eq!(res.observed.unwrap().element_window, Some(200));

        // Targeting sheet 200 when popup actually lives in parent 7 (outside sheet) -> allowed.
        let mut popup_in_parent = FakeAxNode::element(3, "AXPopUpButton", parent);
        popup_in_parent.nearest_ancestor = Some(AxWindowId::window(7));
        let mut ops = FakePopupOps::new(Ok(FocusedProbe::Element(popup_in_parent)));
        let res = popup_key_refusal_with(42, 200, None, None, true, "pressing \"space\"", &mut ops)
            .expect("ok");
        assert!(res.refusal.is_none());
        assert_eq!(ops.sheet_child_calls, 1);

        // Targeting parent 7: `window_has_sheets = false` skips `AXChildren`, while
        // `window_has_sheets = true` runs it; both refuse the closed popup.
        let mut ops_no_sheet = FakePopupOps::new(Ok(FocusedProbe::Element(popup_in_sheet.clone())));
        let res_no_sheet = popup_key_refusal_with(
            42,
            7,
            None,
            None,
            false,
            "pressing \"space\"",
            &mut ops_no_sheet,
        )
        .expect("ok");
        assert!(res_no_sheet.refusal.is_some());
        assert_eq!(ops_no_sheet.sheet_child_calls, 0);

        let mut ops_with_sheet = FakePopupOps::new(Ok(FocusedProbe::Element(popup_in_sheet)));
        let res_with_sheet = popup_key_refusal_with(
            42,
            7,
            None,
            None,
            true,
            "pressing \"space\"",
            &mut ops_with_sheet,
        )
        .expect("ok");
        assert!(res_with_sheet.refusal.is_some());
        assert_eq!(ops_with_sheet.sheet_child_calls, 1);

        // `target_may_have_sheets` matches gate exact-window and focused-sheet proofs.
        assert!(!target_may_have_sheets(
            true,
            Some(AxWindowId::window(7)),
            7
        ));
        assert!(!target_may_have_sheets(true, None, 7));
        assert!(target_may_have_sheets(
            true,
            Some(AxWindowId::sheet(200, 7)),
            7
        ));
        assert!(!target_may_have_sheets(
            true,
            Some(AxWindowId::sheet(200, 99)),
            7
        ));
        assert!(target_may_have_sheets(
            false,
            Some(AxWindowId::window(7)),
            200
        ));
    }

    #[test]
    fn popup_check_timeout_and_errors_never_poison_action_snapshot() {
        use crate::ax::bindings::{
            kAXErrorAPIDisabled, kAXErrorAttributeUnsupported, kAXErrorCannotComplete,
            kAXErrorFailure, kAXErrorNoValue,
        };
        use crate::ax::exact_target::classify_focused_attr_read;
        use cua_driver_core::os::{Effect, RefusalCode};

        let now = Instant::now();
        let future = now + Duration::from_secs(5);
        let past = now - Duration::from_millis(5);
        let active = AtomicBool::new(false);
        let cancelled = AtomicBool::new(true);

        assert_eq!(
            classify_focused_attr_read::<u32>(
                Ok(Some(11)),
                Duration::ZERO,
                2.0,
                Some(future),
                Some(&active),
                now
            ),
            Ok(FocusedProbe::Element(11))
        );
        assert_eq!(
            classify_focused_attr_read::<u32>(
                Err(kAXErrorNoValue),
                Duration::ZERO,
                2.0,
                Some(future),
                Some(&active),
                now
            ),
            Ok(FocusedProbe::Absent)
        );
        assert_eq!(
            classify_focused_attr_read::<u32>(
                Err(kAXErrorAttributeUnsupported),
                Duration::ZERO,
                2.0,
                Some(future),
                Some(&active),
                now
            ),
            Ok(FocusedProbe::Absent)
        );
        assert_eq!(
            classify_focused_attr_read::<u32>(
                Ok(None),
                Duration::ZERO,
                2.0,
                Some(past),
                Some(&active),
                now
            ),
            Err(AxIpcStop::Timeout)
        );
        assert_eq!(
            classify_focused_attr_read::<u32>(
                Err(kAXErrorCannotComplete),
                Duration::from_millis(1_600),
                2.0,
                Some(future),
                Some(&active),
                now
            ),
            Err(AxIpcStop::AppUnresponsive)
        );
        assert_eq!(
            classify_focused_attr_read::<u32>(
                Err(kAXErrorCannotComplete),
                Duration::from_millis(200),
                0.25,
                Some(future),
                Some(&active),
                now
            ),
            Err(AxIpcStop::Timeout)
        );
        assert_eq!(
            classify_focused_attr_read::<u32>(
                Err(kAXErrorCannotComplete),
                Duration::from_millis(1),
                2.0,
                Some(past),
                Some(&active),
                now
            ),
            Err(AxIpcStop::Timeout)
        );
        assert_eq!(
            classify_focused_attr_read::<u32>(
                Err(kAXErrorCannotComplete),
                Duration::from_millis(1),
                2.0,
                Some(future),
                Some(&cancelled),
                now
            ),
            Err(AxIpcStop::Timeout)
        );
        for err in [kAXErrorCannotComplete, kAXErrorFailure, kAXErrorAPIDisabled] {
            assert_eq!(
                classify_focused_attr_read::<u32>(
                    Err(err),
                    Duration::from_millis(1),
                    2.0,
                    Some(future),
                    Some(&active),
                    now
                ),
                Ok(FocusedProbe::Unresolved),
                "fast non-absent error {err} must not be treated as authoritative absence"
            );
        }

        // `ActionWindowSnapshot` stays empty on `AppUnresponsive`, `Timeout`, and `Unresolved`,
        // and fails closed cleanly on `AppUnresponsive` / `Timeout`.
        let stamp = FocusedElementStamp {
            pid: 42,
            observer_generation: 1,
            epoch: 10,
            focus_epoch: 5,
        };
        for stop in [AxIpcStop::AppUnresponsive, AxIpcStop::Timeout] {
            let mut snapshot = ActionWindowSnapshot::default();
            let err =
                apply_popup_check_outcome(&mut snapshot, 42, 7, Ok(Err(PopupWorkerStop::Ax(stop))))
                    .expect_err("must fail closed");
            let fault = err.fault().expect("must be fault");
            assert_eq!(fault.code, RefusalCode::AppUnresponsive);
            assert_eq!(fault.effect, Effect::Refused);
            assert!(fault.escalation.is_none());
            assert!(!fault.detail.contains("  "), "no double spaces");
            assert_eq!(
                snapshot.cached_focused_element_window_at(42, 7, true, 10, Some((1, 5))),
                None
            );
        }

        // Bounded worker hard-timeout / panic stops map cleanly without escalation.
        let mut snapshot = ActionWindowSnapshot::default();
        let app_stall = apply_popup_check_outcome(&mut snapshot, 42, 7, Err(Stalled::App))
            .expect_err("must fail closed");
        let fault = app_stall.fault().expect("must be fault");
        assert_eq!(fault.code, RefusalCode::AppUnresponsive);
        assert_eq!(fault.effect, Effect::Refused);
        assert!(fault.escalation.is_none());

        let worker_stall = apply_popup_check_outcome(&mut snapshot, 42, 7, Err(Stalled::Worker))
            .expect_err("must fail closed");
        let fault = worker_stall.fault().expect("must be fault");
        assert_eq!(fault.code, RefusalCode::FacilityUnavailable);
        assert_eq!(fault.reason, Some(gate::WINDOWSERVER_BUSY));
        assert_eq!(fault.effect, Effect::Refused);
        assert!(fault.escalation.is_none());

        // `Unresolved` does not call `seed_focused_element`.
        let mut ops = FakePopupOps::new(Ok(FocusedProbe::Unresolved));
        let unresolved =
            popup_key_refusal_with(42, 7, None, None, false, "pressing \"space\"", &mut ops)
                .expect("ok");
        assert!(unresolved.refusal.is_none());
        assert!(unresolved.observed.is_none());
        let mut snapshot = ActionWindowSnapshot::default();
        let cached = build_cached_focused_observation::<Ax>(42, true, 10, Some((1, 5)), None);
        apply_popup_check_outcome(
            &mut snapshot,
            42,
            7,
            Ok(Ok((None, OnScreenWindows::default(), cached))),
        )
        .expect("ok");
        assert_eq!(
            snapshot.cached_focused_element_window_at(42, 7, true, 10, Some((1, 5))),
            None
        );

        // Authoritative `Absent` DOES seed `Some(None)`.
        let mut ops = FakePopupOps::new(Ok(FocusedProbe::Absent));
        let absent =
            popup_key_refusal_with(42, 7, None, None, false, "pressing \"space\"", &mut ops)
                .expect("ok");
        assert!(absent.refusal.is_none());
        assert_eq!(
            absent.observed,
            Some(PopupCheckObservation {
                in_window: None,
                element_window: None,
            })
        );
        let cached = build_cached_focused_observation::<Ax>(
            42,
            true,
            10,
            Some((1, 5)),
            Some(PopupCheckObservation {
                in_window: None,
                element_window: None,
            }),
        );
        apply_popup_check_outcome(
            &mut snapshot,
            42,
            7,
            Ok(Ok((None, OnScreenWindows::default(), cached))),
        )
        .expect("ok");
        assert_eq!(
            snapshot.cached_focused_element_window_at(42, 7, true, 10, Some((1, 5))),
            Some((None, stamp))
        );

        // Authoritative `Element` seeds its window id.
        let mut snapshot = ActionWindowSnapshot::default();
        let self_ax = Ax::app(std::process::id() as i32).expect("self AXUIElement");
        let cached = build_cached_focused_observation(
            42,
            true,
            10,
            Some((1, 5)),
            Some(PopupCheckObservation {
                in_window: Some(self_ax),
                element_window: Some(7),
            }),
        );
        apply_popup_check_outcome(
            &mut snapshot,
            42,
            7,
            Ok(Ok((None, OnScreenWindows::default(), cached))),
        )
        .expect("ok");
        assert_eq!(
            snapshot.cached_focused_element_window_at(42, 7, true, 10, Some((1, 5))),
            Some((Some(7), stamp))
        );

        // `AxIpcStop` returned by batched attribute read, sheet child scan, or
        // open-menu check propagates out without yielding a cached observation.
        let mut parent = FakeAxNode::window(1, 7);
        parent.has_sheet_child = true;
        let popup = FakeAxNode::element(2, "AXPopUpButton", parent);

        let mut ops = FakePopupOps::new(Ok(FocusedProbe::Element(popup.clone())));
        ops.role_and_window_err = Some(AxIpcStop::Timeout);
        assert!(matches!(
            popup_key_refusal_with(42, 7, None, None, false, "pressing \"space\"", &mut ops),
            Err(AxIpcStop::Timeout)
        ));

        let mut ops = FakePopupOps::new(Ok(FocusedProbe::Element(popup.clone())));
        ops.sheet_child_err = Some(AxIpcStop::AppUnresponsive);
        assert!(matches!(
            popup_key_refusal_with(42, 7, None, None, true, "pressing \"space\"", &mut ops),
            Err(AxIpcStop::AppUnresponsive)
        ));

        let mut ops = FakePopupOps::new(Ok(FocusedProbe::Element(popup.clone())));
        ops.menu_open = Err(AxIpcStop::Timeout);
        assert!(matches!(
            popup_key_refusal_with(42, 7, None, None, false, "pressing \"space\"", &mut ops),
            Err(AxIpcStop::Timeout)
        ));

        // `AppUnresponsive` from `owning_window_id` and `nearest_window_ancestor`
        // propagates fail-closed instead of collapsing to `Ok(None)`.
        let mut ops = FakePopupOps::new(Ok(FocusedProbe::Element(popup.clone())));
        ops.owning_window_id_err = Some(AxIpcStop::AppUnresponsive);
        assert!(matches!(
            popup_key_refusal_with(42, 7, None, None, true, "pressing \"space\"", &mut ops),
            Err(AxIpcStop::AppUnresponsive)
        ));

        let mut ops = FakePopupOps::new(Ok(FocusedProbe::Element(popup)));
        ops.nearest_ancestor_err = Some(AxIpcStop::AppUnresponsive);
        assert!(matches!(
            popup_key_refusal_with(42, 7, None, None, true, "pressing \"space\"", &mut ops),
            Err(AxIpcStop::AppUnresponsive)
        ));
    }

    #[test]
    fn non_popup_with_mismatched_ax_window_leaves_observed_none_and_details_respect_cancel() {
        // Focused text field whose `AXWindow` is an attached `AXSheet` (wid 200)
        // while targeting parent window 7 with `window_has_sheets == false`.
        let sheet = FakeAxNode {
            id: 20,
            role: Some("AXSheet"),
            window: None,
            window_id: Some(200),
            owning_window_id: Some(AxWindowId::sheet(200, 7)),
            has_sheet_child: false,
            nearest_ancestor: None,
            value: "",
            label: "",
        };
        let sheet_field = FakeAxNode::element(21, "AXTextField", sheet);
        let mut ops = FakePopupOps::new(Ok(FocusedProbe::Element(sheet_field)));
        let res = popup_key_refusal_with(42, 7, None, None, false, "pressing \"space\"", &mut ops)
            .expect("ok");
        assert!(res.refusal.is_none());
        assert_eq!(res.observed, None);
        assert_eq!(ops.sheet_child_calls, 0);

        // `ActionWindowSnapshot` stays unseeded (not `Some(None)`), so
        // `dispatch_with_ax_oracle` still confirms AX changes on the attached
        // sheet keystroke.
        let mut snapshot = ActionWindowSnapshot::default();
        let cached = build_cached_focused_observation::<Ax>(42, true, 10, Some((1, 5)), None);
        assert!(cached.is_none());
        apply_popup_check_outcome(
            &mut snapshot,
            42,
            7,
            Ok(Ok((res.refusal, OnScreenWindows::default(), cached))),
        )
        .expect("ok");
        assert_eq!(
            snapshot.cached_focused_element_window_at(42, 7, true, 10, Some((1, 5))),
            None
        );

        // `read_popup_details_within` short-circuits immediately when cancelled or expired.
        let app = Ax::app(std::process::id() as i32).expect("self AXUIElement");
        let cancelled = AtomicBool::new(true);
        let active = AtomicBool::new(false);
        let future = Instant::now() + Duration::from_secs(5);
        let expired = Instant::now() - Duration::from_millis(10);
        assert_eq!(
            unsafe { read_popup_details_within(*app, Some(future), Some(&cancelled)) },
            PopupElementDetails::default()
        );
        assert_eq!(
            unsafe { read_popup_details_within(*app, Some(expired), Some(&active)) },
            PopupElementDetails::default()
        );
    }

    #[tokio::test]
    async fn popup_check_shares_single_gate_deadline_and_skips_when_ineligible() {
        use cua_driver_core::os::{Effect, RefusalCode};

        assert!(should_run_popup_check(false, false, false, "space", &[]));
        assert!(!should_run_popup_check(false, true, false, "space", &[]));
        assert!(!should_run_popup_check(true, false, false, "space", &[]));
        assert!(!should_run_popup_check(false, false, true, "space", &[]));
        assert!(!should_run_popup_check(false, false, false, "a", &[]));
        assert!(!should_run_popup_check(
            false,
            false,
            false,
            "space",
            &["cmd"]
        ));

        let gate_started = Instant::now();
        let gate_deadline = gate_started + gate::HARD_DEADLINE;
        assert_eq!(gate::HARD_DEADLINE, Duration::from_millis(5_500));

        // 1. After gate consumes 3.0 s, popup_check receives only the remaining 2.5 s.
        let observed_remaining = Cell::new(None);
        let observed_sheets = Cell::new(None);
        run_after_gate_popup_check_with(
            42,
            7,
            SnapshotGateOutcome {
                under_lock: false,
                ax_target_exact: true,
                focused_window: Some(AxWindowId::window(7)),
            },
            gate_deadline,
            gate_started + Duration::from_secs(3),
            |remaining, has_sheets| {
                observed_remaining.set(Some(remaining));
                observed_sheets.set(Some(has_sheets));
                async { Ok(()) }
            },
        )
        .await
        .expect("ok");
        assert_eq!(observed_remaining.get(), Some(Duration::from_millis(2_500)));
        assert_eq!(observed_sheets.get(), Some(false));

        // 2. Exhausted shared deadline fails closed immediately without invoking popup_check.
        let called = Cell::new(false);
        let err = run_after_gate_popup_check_with(
            42,
            7,
            SnapshotGateOutcome {
                under_lock: false,
                ax_target_exact: true,
                focused_window: Some(AxWindowId::window(7)),
            },
            gate_deadline,
            gate_deadline + Duration::from_millis(1),
            |_, _| {
                called.set(true);
                async { Ok(()) }
            },
        )
        .await
        .expect_err("must fail closed when budget is exhausted");
        assert!(!called.get());
        assert_eq!(
            err.fault().expect("fault").code,
            RefusalCode::AppUnresponsive
        );

        // 3. Under-lock gate outcome skips popup_check entirely (even with zero remaining budget).
        let called = Cell::new(false);
        run_after_gate_popup_check_with(
            42,
            7,
            SnapshotGateOutcome {
                under_lock: true,
                ax_target_exact: false,
                focused_window: None,
            },
            gate_deadline,
            gate_deadline + Duration::from_millis(1),
            |_, _| {
                called.set(true);
                async { Ok(()) }
            },
        )
        .await
        .expect("under-lock press skips popup_check");
        assert!(!called.get());

        // 4. `menu_would_raise == false` (frontmost or uncovered) skips AX probe entirely.
        let mut ops = FakePopupOps::new(Err(AxIpcStop::AppUnresponsive));
        let (res, stamp) = run_popup_worker_with(
            42,
            7,
            None,
            false,
            "pressing \"space\"",
            || false,
            || false,
            || panic!("must not enter AX phase when menu would not raise"),
            &mut ops,
        )
        .expect("ok");
        assert!(res.refusal.is_none());
        assert!(res.observed.is_none());
        assert_eq!(stamp, Option::<()>::None);
        assert_eq!(ops.probe_focused_calls, 0);

        // 5. WindowServer expiry between `menu_would_raise` and AX phase maps to `windowserver_busy`.
        let mut ops = FakePopupOps::new(Ok(FocusedProbe::Absent));
        let stop = run_popup_worker_with(
            42,
            7,
            None,
            false,
            "pressing \"space\"",
            || true,
            || true,
            || -> (Option<FakeAxNode>, ()) { panic!("must not enter AX phase after expiry") },
            &mut ops,
        )
        .err()
        .expect("must stop");
        assert_eq!(stop, PopupWorkerStop::WindowServerTimeout);
        let mut snapshot = ActionWindowSnapshot::default();
        let refusal = apply_popup_check_outcome(&mut snapshot, 42, 7, Ok(Err(stop)))
            .expect_err("must refuse");
        let fault = refusal.fault().expect("must be fault");
        assert_eq!(fault.code, RefusalCode::FacilityUnavailable);
        assert_eq!(fault.reason, Some(gate::WINDOWSERVER_BUSY));
        assert_eq!(fault.effect, Effect::Refused);
        assert!(fault.escalation.is_none());
    }

    #[test]
    fn fenced_on_screen_seed_preserves_gate_speculative_window_path() {
        let win = crate::windows::fixture(77, 42, 0, [0.0, 0.0, 400.0, 300.0]);
        let snap = cua_driver_core::desktop_state::DesktopSnapshot {
            connected: true,
            windows_epoch: 5,
            epoch: 9,
            ..Default::default()
        };
        let mut action_snapshot = ActionWindowSnapshot::default();
        action_snapshot.seed_on_screen(OnScreenWindows::from_captured_fenced_for_test(
            vec![win.clone()],
            snap,
        ));
        assert_eq!(
            action_snapshot.on_screen().as_deref().map(<[_]>::len),
            Some(1)
        );
        assert!(action_snapshot.cached_window_description(77).is_none());

        let mut unfenced_snapshot = ActionWindowSnapshot::default();
        unfenced_snapshot.seed_on_screen(OnScreenWindows::from_captured(vec![win.clone()], (5, 9)));
        assert_eq!(
            unfenced_snapshot
                .cached_window_description(77)
                .map(|w| w.window_id),
            Some(77)
        );

        action_snapshot.seed_window_description(win);
        assert_eq!(
            action_snapshot
                .cached_window_description(77)
                .map(|w| w.window_id),
            Some(77)
        );
    }

    #[test]
    fn popup_check_preserves_cooperative_margin_before_hard_deadline() {
        assert_eq!(gate::COOPERATIVE_MARGIN, Duration::from_millis(500));
        assert_eq!(
            gate::HARD_DEADLINE,
            gate::COOPERATIVE_BUDGET + gate::COOPERATIVE_MARGIN
        );
        let gate_started = Instant::now();
        let coop_deadline = gate_started + gate::COOPERATIVE_BUDGET;
        let now_in_margin = coop_deadline + Duration::from_millis(50);
        assert!(now_in_margin < gate_started + gate::HARD_DEADLINE);

        let mut ops = FakePopupOps::new(Ok(FocusedProbe::Absent));
        let stop = run_popup_worker_with(
            42,
            7,
            None,
            false,
            "pressing \"space\"",
            || true,
            || now_in_margin >= coop_deadline,
            || -> (Option<FakeAxNode>, ()) {
                panic!("must not enter AX phase once cooperative deadline expired")
            },
            &mut ops,
        )
        .err()
        .expect("must stop before entering AX phase");
        assert_eq!(stop, PopupWorkerStop::WindowServerTimeout);
    }
}

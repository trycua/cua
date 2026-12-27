// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Press one key, with modifiers. In the background it goes to the exact
//! window: a menu shortcut through the menu item it stands for, any other key
//! as an event addressed to the process while that window is its key window. In
//! the foreground it goes through the global queue.

use super::{
    cursor::{position_desktop_keyboard_cursor, position_keyboard_cursor_with_bounds},
    gate::{Asked, GateTelemetry},
    guarded::{run_guarded_with_snapshot, run_input},
    key_scope::{
        acquire_key_scope_with_hints, locked_keys_may_send, locked_pixel_refusal,
        window_keyboard_action, KeyScopeHints, LOCKED_KEYS_STOPPED,
    },
    menu::{
        equivalent::{self, Combo, Equivalent, Ran, Subject},
        raise,
    },
    native::{event_transport, Native},
    pixel_focus::focus_by_pixel,
    popup::{is_page_drawn_dropdown, popup_menu_is_open},
    refuse::input_refusal,
    text::{
        classify_target_web_area, is_browser_pid, is_chromium_embedder, web_readback_is_untrusted,
        window_focus_is_browser_chrome_field, WebAreaClassification,
    },
};
use crate::{
    apps,
    ax::{
        bindings::{copy_bool_attr, copy_string_attr, AXUIElementRef, Ax},
        exact_target::{addressed_or_focused, probe_focused_element_in_window, AxWindowId},
        snapshot::RetainedElement,
    },
    events::{active_focused_element_observer_state, AxSignal, AxWait},
    input::{
        ax_actions,
        keyboard::{
            is_screen_sharing_pid, opens_popup_menu, press_key, press_key_bare_global,
            press_key_direct, press_key_global, press_key_while,
        },
        skylight::{self, ForegroundTarget, WindowKeyScope},
    },
    key_focus_guard::{menu_would_raise, stacked},
    window_change_detector::WindowChangeDetector,
    windows::{ActionWindowSnapshot, FocusedElementStamp, OnScreenWindows, PanelRoute},
};
use async_trait::async_trait;
use cua_driver_core::{
    action_record::{ActionTransport, EscalationKind, EvidenceKind},
    background_input::BackgroundAction,
    delivery::DeliveryMode,
    desktop_state::{desktop, spawn_blocking},
    os_backend::{
        DeliveryOutcome, FocusClick, Input, InputFault, Key, KeyForwarder, Note, Perform,
        RaisingMenu, Refusal,
    },
};
use std::time::{Duration, Instant};

const SLOW_PRESS_KEY_LOG_MS: u64 = 1_000;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
struct PressKeyTimings {
    popup_check: u64,
    menu_equiv: u64,
    gate: u64,
    toolkit_detect: u64,
    key_scope_enter: u64,
    watch_snap: u64,
    deliver: u64,
    watch_detect: u64,
    chromium_check: u64,
    key_scope_drop: u64,
    total: u64,
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

fn should_log_slow_press_key_timings(timings: &PressKeyTimings) -> bool {
    timings.total > SLOW_PRESS_KEY_LOG_MS
}

fn log_press_key_timings(
    pid: i32,
    window_id: Option<u32>,
    foreground: bool,
    desktop: bool,
    ok: bool,
    timings: &PressKeyTimings,
) {
    if should_log_slow_press_key_timings(timings) {
        let timings_json = serde_json::to_string(timings).unwrap_or_default();
        tracing::warn!(
            pid,
            window_id = ?window_id,
            foreground,
            desktop,
            ok,
            popup_check_ms = timings.popup_check,
            menu_equiv_ms = timings.menu_equiv,
            gate_ms = timings.gate,
            toolkit_detect_ms = timings.toolkit_detect,
            key_scope_enter_ms = timings.key_scope_enter,
            watch_snap_ms = timings.watch_snap,
            deliver_ms = timings.deliver,
            watch_detect_ms = timings.watch_detect,
            chromium_check_ms = timings.chromium_check,
            key_scope_drop_ms = timings.key_scope_drop,
            total_ms = timings.total,
            timings_ms = %timings_json,
            "press_key timing summary"
        );
    } else if tracing::enabled!(tracing::Level::DEBUG) {
        let timings_json = serde_json::to_string(timings).unwrap_or_default();
        tracing::debug!(
            pid,
            window_id = ?window_id,
            foreground,
            desktop,
            ok,
            popup_check_ms = timings.popup_check,
            menu_equiv_ms = timings.menu_equiv,
            gate_ms = timings.gate,
            toolkit_detect_ms = timings.toolkit_detect,
            key_scope_enter_ms = timings.key_scope_enter,
            watch_snap_ms = timings.watch_snap,
            deliver_ms = timings.deliver,
            watch_detect_ms = timings.watch_detect,
            chromium_check_ms = timings.chromium_check,
            key_scope_drop_ms = timings.key_scope_drop,
            total_ms = timings.total,
            timings_ms = %timings_json,
            "press_key timing summary"
        );
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct AxKeyState {
    value: Option<String>,
    selected: Option<bool>,
}

fn validate_post_target(pid: i32) -> anyhow::Result<()> {
    // Both SLEventPostToPid and CGEventPostToPid are void APIs. A successful
    // call proves only that the request was accepted for posting, not that the
    // target consumed it. Reject the one positive pre-post failure oracle macOS
    // exposes: a process that no longer exists.
    apps::process_exists(pid).map_err(|error| {
        anyhow::anyhow!("target pid {pid} is not available for event posting: {error}")
    })
}

fn read_native_ax_key_state(element_ptr: usize) -> Option<AxKeyState> {
    let element = element_ptr as AXUIElementRef;
    let state = AxKeyState {
        value: unsafe { copy_string_attr(element, "AXValue") },
        selected: unsafe { copy_bool_attr(element, "AXSelected") },
    };
    (state.value.is_some() || state.selected.is_some()).then_some(state)
}

fn dispatch_with_ax_oracle_with<E>(
    resolve_element: impl FnOnce() -> Option<E>,
    mut classify_web_area: impl FnMut(&E) -> WebAreaClassification,
    mut read_state: impl FnMut(&E) -> Option<AxKeyState>,
    dispatch: impl FnOnce() -> anyhow::Result<()>,
    poll: impl FnOnce(&mut dyn FnMut() -> bool) -> bool,
) -> anyhow::Result<bool> {
    let element = resolve_element();
    // Hoist definitive `WebContent` / `NonWebContent` classifications across
    // the bounded 60 ms poll because the retained element handle does not
    // change. Keep re-checking `Incomplete` (e.g. a transient `AXRole` read
    // failure) so a later tick can still observe `WebContent` and suppress
    // untrusted shim readback.
    let mut cached_classification: Option<WebAreaClassification> = None;
    let mut is_untrusted = |el: &E| match cached_classification {
        Some(class) => web_readback_is_untrusted(class),
        None => {
            let class = classify_web_area(el);
            if matches!(
                class,
                WebAreaClassification::WebContent | WebAreaClassification::NonWebContent
            ) {
                cached_classification = Some(class);
            }
            web_readback_is_untrusted(class)
        }
    };
    let before = element
        .as_ref()
        .and_then(|el| (!is_untrusted(el)).then(|| read_state(el)).flatten());
    let result = dispatch();
    // Native controls normally publish their new value/selection on the next
    // run-loop turn. Read the exact retained element until it changes, so a
    // focus move cannot become false confirmation from a different control,
    // and give up after the bound.
    let changed = match (&before, element.as_ref()) {
        (Some(before), Some(el)) => {
            let mut check = || {
                !is_untrusted(el)
                    && read_state(el).is_some_and(|after| ax_state_changed(before, &after))
            };
            poll(&mut check)
        }
        _ => false,
    };
    result?;
    Ok(changed)
}

fn dispatch_with_ax_oracle(
    pid: i32,
    window_id: Option<u32>,
    explicit_element_ptr: Option<usize>,
    dispatch: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<bool> {
    dispatch_with_ax_oracle_cached(pid, window_id, explicit_element_ptr, None, dispatch)
}

fn dispatch_with_ax_oracle_cached(
    pid: i32,
    window_id: Option<u32>,
    explicit_element_ptr: Option<usize>,
    cached_focused: Option<Option<Ax>>,
    dispatch: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<bool> {
    let wait = AxWait::arm(pid, &[AxSignal::ValueChanged, AxSignal::Selection]);
    dispatch_with_ax_oracle_with(
        || match (explicit_element_ptr, cached_focused) {
            (None, Some(element)) => element,
            _ => addressed_or_focused(pid, window_id, explicit_element_ptr),
        },
        |el| classify_target_web_area(pid, Some(**el as usize), window_id),
        |el| read_native_ax_key_state(**el as usize),
        dispatch,
        |check| {
            wait.until(AX_ORACLE_WAIT, |_| check().then_some(()))
                .is_some()
        },
    )
}

/// Longest the oracle waits for the element to publish the key's effect.
const AX_ORACLE_WAIT: Duration = Duration::from_millis(60);

fn ax_state_changed(before: &AxKeyState, after: &AxKeyState) -> bool {
    matches!((&before.value, &after.value), (Some(before), Some(after)) if before != after)
        || matches!((before.selected, after.selected), (Some(before), Some(after)) if before != after)
}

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
    sent.note(Note::ChromiumKeys).escalate(
        EscalationKind::RetryWithForegroundDelivery,
        "retry with delivery_mode:\"foreground\" if the user allows the window to come forward",
    )
}

/// Whether a key press must first be checked against a covered popup: a
/// background press, addressed by element or to the window's focus (not the
/// pixel form, whose click is gated on its own), of a key that opens a popup
/// menu. Foreground presses are the caller's explicit choice and go through.
fn key_may_open_background_popup(
    foreground: bool,
    pixel_form: bool,
    key: &str,
    modifiers: &[&str],
) -> bool {
    !foreground && !pixel_form && opens_popup_menu(key, modifiers)
}

/// Refusal for a key that would open the menu of a closed popup button in a
/// window another app covers. The popup is the addressed element, or without
/// an `element_token` the window's focused element. A web menu button draws its
/// menu in the page, which raises nothing, so its keys are sent.
type FocusedElementProbe = (Option<Ax>, Option<u32>);

fn popup_key_refusal_with_focused(
    pid: i32,
    window_id: u32,
    element_index: Option<usize>,
    element_ptr: Option<usize>,
    doing: &str,
    windows: Option<&mut OnScreenWindows>,
) -> (Option<Refusal>, Option<FocusedElementProbe>) {
    let (owned, observed) = match element_ptr {
        Some(ptr) => (unsafe { Ax::retain(ptr as AXUIElementRef) }, None),
        None => {
            let (in_window, element_window) = probe_focused_element_in_window(pid, window_id);
            (in_window.clone(), Some((in_window, element_window)))
        }
    };
    let refusal = owned.and_then(|owned| {
        let element = *owned;
        (unsafe { copy_string_attr(element, "AXRole") }.as_deref() == Some("AXPopUpButton")
            && !popup_menu_is_open(element)
            && menu_would_raise(pid, window_id, windows)
            && !is_page_drawn_dropdown(pid, window_id, element))
        .then(|| {
            let current = unsafe { copy_string_attr(element, "AXValue") }.unwrap_or_default();
            let label = raise::label(element);
            let target = match element_index {
                Some(_) => raise::describe(element_index, "AXPopUpButton", &label),
                None => format!("the focused AXPopUpButton \"{label}\""),
            };
            raise::refusal(
                pid,
                window_id,
                &target,
                RaisingMenu::Open,
                doing,
                Some(&current),
            )
        })
    });
    (refusal, observed)
}

fn should_route_background_menu_equivalent(
    foreground: bool,
    locked_input: bool,
    window_id: Option<u32>,
) -> bool {
    !foreground && !locked_input && window_id.is_some()
}

/// A background key for a sheet the Open and Save Panel Service draws goes to
/// that service, as on the foreground path; any other window takes it itself.
fn press_background_key_with_focused(
    pid: i32,
    wid: u32,
    key: &str,
    modifiers: &[&str],
    cached_focused: Option<AxWindowId>,
) -> anyhow::Result<()> {
    let Some(route) = PanelRoute::find_with_focused(pid, Some(wid), true, cached_focused) else {
        return press_key_direct(pid, key, modifiers);
    };
    if !press_key_while(route.recipient, key, modifiers, || {
        route.holds(pid, Some(wid))
    })? {
        anyhow::bail!("the panel closed before the key was sent, so nothing was sent");
    }
    Ok(())
}

/// Nothing says whether the key arrived, unless the error is one that is known
/// to have come before it.
pub(crate) fn delivery_failed(error: anyhow::Error) -> Refusal {
    if let Some(refusal) = input_refusal(&error) {
        return refusal;
    }
    InputFault::Interrupted {
        tool: "press_key",
        detail: error.to_string(),
        cell: None,
    }
    .into()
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

fn screen_sharing_modifier_delivery_error(
    is_screen_sharing: bool,
    has_modifiers: bool,
    foreground: bool,
    window_id: Option<u32>,
) -> Option<Refusal> {
    if !is_screen_sharing || !has_modifiers || (foreground && window_id.is_some()) {
        return None;
    }
    let app = KeyForwarder::ScreenSharing;
    let tool = "press_key";
    Some(InputFault::ForwardsKeys { tool, app }.into())
}

/// Writes the timings down when the action ends, however it ends.
struct TimingLog {
    started: Instant,
    pid: i32,
    window_id: Option<u32>,
    foreground: bool,
    desktop: bool,
    sent: bool,
    timings: PressKeyTimings,
}

impl TimingLog {
    fn start(input: &Input<Native, Key>) -> Self {
        Self {
            started: Instant::now(),
            pid: input.pid as i32,
            window_id: input.window_id.and_then(|id| u32::try_from(id).ok()),
            foreground: input.call.delivery.is_foreground(),
            desktop: input.desktop,
            sent: false,
            timings: PressKeyTimings::default(),
        }
    }
}

impl Drop for TimingLog {
    fn drop(&mut self) {
        self.timings.total = elapsed_ms(self.started);
        log_press_key_timings(
            self.pid,
            self.window_id,
            self.foreground,
            self.desktop,
            self.sent,
            &self.timings,
        );
    }
}

/// What takes the key, proven, and what proving it already read.
pub(crate) struct KeyAim {
    window: Option<u32>,
    element_index: Option<usize>,
    element: Option<RetainedElement>,
    key: String,
    modifiers: Vec<String>,
    /// The menu item the combo stands for in a background app. Background key
    /// events never reach a native app's menu key equivalents (cmd+a Select
    /// All in TextEdit), so it runs through accessibility (#7892).
    menu: Option<Equivalent>,
    snapshot: ActionWindowSnapshot,
    /// The exact window as its app's key window.
    scope: Option<WindowKeyScope>,
    under_lock: bool,
    log: TimingLog,
}

#[async_trait]
impl Perform<Key> for Native {
    type Aim = KeyAim;

    async fn on_screen(&self, input: Input<Self, Key>) -> Result<DeliveryOutcome, Refusal> {
        let mut log = TimingLog::start(&input);
        position_desktop_keyboard_cursor(&self.state, &input.call).await;
        let (prompt, Key { key, modifiers, .. }) = (input.call.prompt, input.action);
        let started = Instant::now();
        skylight::invalidate_primed_key_windows();
        let pressed = run_input("desktop press_key", move || {
            let modifiers: Vec<&str> = modifiers.iter().map(String::as_str).collect();
            press_key_global(prompt, &key, &modifiers)
        })
        .await;
        log.timings.deliver = elapsed_ms(started);
        skylight::invalidate_primed_key_windows();
        apps::invalidate_frontmost_pid_cache();
        log.sent = pressed.is_ok();
        pressed?;
        Ok(DeliveryOutcome::untargeted(
            ActionTransport::MacosCgEventHid,
        ))
    }

    async fn aim(&self, input: &Input<Self, Key>) -> Result<KeyAim, Refusal> {
        let pid = input.pid as i32;
        let foreground = input.call.delivery.is_foreground();
        let (element_index, window, element) = self.target(input)?;
        validate_post_target(pid).map_err(delivery_failed)?;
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
        if !modifiers.is_empty() && !(foreground && window.is_some()) {
            let sharing = is_screen_sharing_pid(pid);
            let refusal = screen_sharing_modifier_delivery_error(sharing, true, foreground, window);
            if let Some(refusal) = refusal {
                return Err(refusal);
            }
        }
        let mut aim = KeyAim {
            window,
            element_index,
            element,
            key,
            modifiers,
            menu: None,
            snapshot: ActionWindowSnapshot::default(),
            scope: None,
            under_lock: false,
            log: TimingLog::start(input),
        };
        aim.refuse_covered_popup(input).await?;
        if should_route_background_menu_equivalent(foreground, input.action.locked, window) {
            let started = Instant::now();
            if let Some((window, combo)) = window.zip(Combo::parse(&aim.modifiers, &aim.key)) {
                // The lookup walks the app's menus.
                aim.snapshot.invalidate_after_mutation();
                aim.menu = equivalent::lookup(pid, window, combo).await;
            }
            aim.log.timings.menu_equiv = elapsed_ms(started);
        }
        if aim.menu.is_none() {
            aim.prove(input).await?;
        }
        Ok(aim)
    }

    /// The focus click of a pixel target shows the cursor itself, and a menu
    /// command has no place of its own.
    async fn show(&self, input: &Input<Self, Key>, aim: &KeyAim) {
        if input.point.is_none() && aim.menu.is_none() {
            aim.place_cursor(self, input).await;
        }
    }

    async fn focus_at(&self, input: &Input<Self, Key>, aim: &mut KeyAim) -> Result<bool, Refusal> {
        // The menu route focuses the point after it made the window key.
        if aim.menu.is_none() {
            aim.focus_point(self, input).await?;
        }
        Ok(true)
    }

    async fn behind(
        &self,
        input: Input<Self, Key>,
        mut aim: KeyAim,
    ) -> Result<DeliveryOutcome, Refusal> {
        if let Some((item, window_id)) = aim.menu.take().zip(aim.window) {
            let started = Instant::now();
            let subject = Subject {
                os: self,
                call: &input.call,
                pid: input.pid as i32,
                window_id,
                point: input.point,
                element: aim.element.as_ref(),
                element_index: aim.element_index,
            };
            let ran = equivalent::run(item, subject).await;
            aim.log.timings.menu_equiv += elapsed_ms(started);
            apps::invalidate_frontmost_pid_cache();
            match ran? {
                Ran::Menu(sent) => {
                    aim.log.sent = true;
                    return Ok(*sent);
                }
                Ran::Keys(scope) => aim.scope = scope,
            }
            aim.snapshot.invalidate_after_mutation();
            aim.prove(&input).await?;
            if input.point.is_some() {
                aim.focus_point(self, &input).await?;
            } else {
                aim.place_cursor(self, &input).await;
            }
        }
        aim.press(&input).await
    }

    async fn in_front(
        &self,
        input: Input<Self, Key>,
        mut aim: KeyAim,
    ) -> Result<DeliveryOutcome, Refusal> {
        aim.press(&input).await
    }
}

impl KeyAim {
    /// An arrow, Space or Return on a closed popup button opens its menu, and
    /// in a window another app covers that raises the window above the user's.
    /// Refuse before anything is sent; set_value chooses the item by typing
    /// instead.
    async fn refuse_covered_popup(&mut self, input: &Input<Native, Key>) -> Result<(), Refusal> {
        let Some(wid) = self.window else {
            return Ok(());
        };
        let modifiers: Vec<&str> = self.modifiers.iter().map(String::as_str).collect();
        let foreground = input.call.delivery.is_foreground();
        if !key_may_open_background_popup(foreground, input.point.is_some(), &self.key, &modifiers)
        {
            return Ok(());
        }
        let started = Instant::now();
        let (pid, index, element) = (input.pid, self.element_index, self.element.clone());
        let doing = format!("pressing \"{}\"", input.action.key);
        let mut windows = std::mem::take(self.snapshot.on_screen_mut());
        let checked = spawn_blocking(move || {
            let before = desktop().snapshot();
            let observer = active_focused_element_observer_state(pid);
            let (refusal, observed) = popup_key_refusal_with_focused(
                pid as i32,
                wid,
                index,
                element.as_ref().map(RetainedElement::as_ptr),
                &doing,
                Some(&mut windows),
            );
            let seen = observed.and_then(|(in_window, element_window)| {
                let (observer_generation, focus_epoch) = observer?;
                let stamp = FocusedElementStamp {
                    pid,
                    observer_generation,
                    epoch: before.epoch,
                    focus_epoch,
                };
                before
                    .connected
                    .then_some((in_window, element_window, stamp))
            });
            (refusal, windows, seen)
        });
        let checked = checked.await;
        self.log.timings.popup_check = elapsed_ms(started);
        let Ok((refusal, windows, seen)) = checked else {
            return Ok(());
        };
        if let Some(refusal) = refusal {
            return Err(refusal);
        }
        *self.snapshot.on_screen_mut() = windows;
        if let Some((in_window, element_window, stamp)) = seen {
            self.snapshot
                .seed_focused_element(wid, in_window, element_window, stamp);
        }
        Ok(())
    }

    /// Prove the exact window before anything goes out, the focus click of a
    /// pixel target included: a background key is addressed to the process, so
    /// the window must exist, must not be minimized or hidden, and must be its
    /// app's confirmed key window (or be refused as window_not_key). Under a
    /// lock that cannot be confirmed, and the caller accepted that. Foreground
    /// delivery is the caller's explicit last resort: only the window's owner
    /// is checked, so that a closed window fails at once.
    async fn prove(&mut self, input: &Input<Native, Key>) -> Result<(), Refusal> {
        let pid = input.pid as i32;
        let Some(wid) = self.window else {
            return Ok(());
        };
        if input.call.delivery.is_foreground() {
            if input.point.is_none() {
                self.snapshot.on_screen_mut().clear();
                let owner = spawn_blocking(move || skylight::check_window_owner(pid, wid));
                let owner = owner.await.map_err(Refusal::task)?;
                owner.map_err(|error| error.refusal())?;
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
                return Err(InputFault::PasteIntoBrowserField.into());
            }
        }
        let started = Instant::now();
        let asked = Asked {
            pid,
            window_id: wid,
            action: window_keyboard_action(BackgroundAction::GenericKey),
            locked_input: input.action.locked,
        };
        let element = self.element.as_ref().map(RetainedElement::as_ptr);
        let mut telemetry = GateTelemetry::default();
        let under_lock = asked
            .admit_from(&mut self.snapshot, element, &mut telemetry)
            .await;
        self.log.timings.gate = elapsed_ms(started);
        self.under_lock = under_lock?;
        if self.scope.is_none() && !self.under_lock {
            let on_screen = self.snapshot.on_screen();
            let hints = KeyScopeHints {
                focused_window: self.snapshot.cached_focused_window_with_epoch(),
                focused_element_window: self
                    .snapshot
                    .cached_focused_element_window_with_stamp(pid, wid),
                on_screen: on_screen.as_deref().is_some().then(|| on_screen.clone()),
            };
            let scoped = acquire_key_scope_with_hints(pid, Some(wid), false, hints);
            let (scope, timings) = scoped.await?;
            self.log.timings.toolkit_detect = timings.toolkit_detect_ms;
            self.log.timings.key_scope_enter = timings.key_scope_enter_ms;
            self.scope = scope;
        }
        if self
            .scope
            .as_ref()
            .is_some_and(WindowKeyScope::mutated_focus)
        {
            self.snapshot.clear_focus_after_scope_mutation();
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
        let Some(point) = input.point else {
            return Ok(());
        };
        self.snapshot.invalidate_after_mutation();
        let click = FocusClick {
            pid: input.pid,
            window_id: self.window.map(u64::from),
            point,
            native: false,
            parent: &input.call,
        };
        let focused = focus_by_pixel(os, click, input.call.delivery.is_foreground(), None).await;
        if focused.is_err() {
            self.release_scope().await;
        }
        focused.map(drop)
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
            let started = Instant::now();
            scope.release_async().await;
            self.log.timings.key_scope_drop = elapsed_ms(started);
        }
    }

    async fn press(&mut self, input: &Input<Native, Key>) -> Result<DeliveryOutcome, Refusal> {
        let sent = self.press_in_scope(input).await;
        self.release_scope().await;
        self.log.sent = sent.is_ok();
        sent
    }

    async fn press_in_scope(
        &mut self,
        input: &Input<Native, Key>,
    ) -> Result<DeliveryOutcome, Refusal> {
        let (pid, mode) = (input.pid as i32, input.call.delivery);
        let foreground = mode.is_foreground();
        // The focus click already brought the window forward for its keys.
        let front = foreground && input.point.is_none();
        let (window, under_lock, locked) = (self.window, self.under_lock, input.action.locked);
        // Return on a search box opens a results popover, and a menu shortcut
        // opens windows. Both reads ask WindowServer.
        let started = Instant::now();
        let mut snapshot = std::mem::take(&mut self.snapshot);
        let watched = spawn_blocking(move || {
            let prior_front = snapshot.prior_front();
            let watch =
                WindowChangeDetector::snapshot_with_windows(prior_front, snapshot.on_screen_mut());
            (snapshot, prior_front, watch)
        });
        let watched = watched.await;
        self.log.timings.watch_snap = elapsed_ms(started);
        let (snapshot, prior_front, watch) = watched.map_err(Refusal::task)?;
        let stack = snapshot.on_screen().as_deref().map(stacked);
        let reuse = !foreground && input.point.is_none() && !under_lock && self.element.is_none();
        let seen = window.filter(|_| reuse);
        let seen_window = seen.and_then(|_| snapshot.cached_focused_window_with_epoch());
        let seen_element =
            seen.and_then(|wid| snapshot.cached_focused_element_in_window_with_stamp(pid, wid));
        let prompt = input.call.prompt;
        let element = self.element.take();
        let (key, modifiers) = (self.key.clone(), self.modifiers.clone());
        let press = move || {
            let element = element.as_ref().map(RetainedElement::as_ptr);
            let modifiers: Vec<&str> = modifiers.iter().map(String::as_str).collect();
            let focused = |send: &dyn Fn() -> anyhow::Result<()>| {
                ax_actions::with_confirmed_key_focus(
                    pid,
                    element,
                    ax_actions::focus_element,
                    |target| ax_actions::element_has_keyboard_focus(pid, target),
                    send,
                )
            };
            if front {
                desktop().note_activation();
                let wid = window.ok_or_else(|| {
                    anyhow::anyhow!("delivery_mode=foreground requires window_id for press_key")
                })?;
                // A sheet the Open and Save Panel Service draws takes its keys
                // in that process; the HID queue only reaches the app that
                // owns the frame.
                if let Some(route) = PanelRoute::find(pid, Some(wid), true) {
                    return dispatch_with_ax_oracle(pid, window, element, || {
                        let sent = press_key_while(route.recipient, &key, &modifiers, || {
                            route.holds(pid, Some(wid))
                        })?;
                        anyhow::ensure!(
                            sent,
                            "the panel closed before the key was sent, so nothing was sent"
                        );
                        Ok(())
                    });
                }
                // Keep the exact target in front through a real HID key pair,
                // then restore. Chromium and Electron may drop events that are
                // addressed to the process even while in front. Activation can
                // replace the first responder, so the focus is confirmed with
                // the window held.
                let target = ForegroundTarget {
                    owner_verified: true,
                    ..ForegroundTarget::hid(pid, wid)
                };
                return dispatch_with_ax_oracle(pid, window, element, || {
                    target.run(|| focused(&|| press_key_bare_global(prompt, pid, &key, &modifiers)))
                });
            }
            // locked_input under a lock: the key alone, only while the gate
            // still holds, with nothing read back.
            if let Some(wid) = window.filter(|_| under_lock) {
                let may_send = || locked_keys_may_send(pid, wid);
                let sent = press_key_while(pid, &key, &modifiers, may_send)?;
                anyhow::ensure!(sent, "{LOCKED_KEYS_STOPPED}");
                return Ok(false);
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
            dispatch_with_ax_oracle_cached(pid, window, element, seen_element, || {
                focused(&|| match window {
                    Some(wid) if !foreground && !locked => {
                        press_background_key_with_focused(pid, wid, &key, &modifiers, seen_window)
                    }
                    _ => press_key(pid, &key, &modifiers),
                })
            })
        };
        let (pressed_key, changes, timings) = run_guarded_with_snapshot(
            (!foreground).then_some(pid),
            prior_front,
            "press_key.CGEvent",
            watch,
            stack,
            press,
        )
        .await;
        self.log.timings.deliver = timings.deliver_ms;
        self.log.timings.watch_detect = timings.watch_detect_ms;

        let confirmed = pressed_key.map_err(delivery_failed)?;
        let mut chromium = false;
        if !foreground && !confirmed && !under_lock {
            let started = Instant::now();
            let embedder = spawn_blocking(move || is_chromium_embedder(pid));
            chromium = embedder.await.unwrap_or(false);
            self.log.timings.chromium_check = elapsed_ms(started);
        }
        let sent = pressed(confirmed, mode, chromium);
        Ok(changes.after(sent.noted(under_lock.then_some(Note::ScreenLocked))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::os::testing::Published;

    #[test]
    fn paste_combo_detection() {
        let m = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(is_paste_combo(&m(&["cmd"]), "v"));
        assert!(is_paste_combo(&m(&["Command", "shift"]), "V"));
        assert!(!is_paste_combo(&m(&["ctrl"]), "v"));
        assert!(!is_paste_combo(&m(&["cmd"]), "c"));
    }

    #[test]
    fn screen_sharing_modifier_hotkeys_fail_closed_without_foreground_window() {
        for (foreground, window_id) in [(false, None), (false, Some(7)), (true, None)] {
            let result = screen_sharing_modifier_delivery_error(true, true, foreground, window_id)
                .expect("unsafe Screen Sharing modifier route must be refused");
            let structured = result.fields();
            assert_eq!(structured["code"], "SCREEN_SHARING_REQUIRES_FOREGROUND_HID");
            assert_eq!(structured["effect"], "refused");
            assert_eq!(structured["escalation"]["recommended"], "foreground");
            assert_eq!(structured["escalation"]["requires"][0], "window_id");
        }
        assert!(screen_sharing_modifier_delivery_error(true, true, true, Some(7)).is_none());
        assert!(screen_sharing_modifier_delivery_error(true, false, false, None).is_none());
        assert!(screen_sharing_modifier_delivery_error(false, true, false, None).is_none());
    }

    #[test]
    fn targeted_key_requires_focus_readback_before_dispatch() {
        use std::cell::RefCell;
        let events = RefCell::new(Vec::new());
        let result = crate::input::ax_actions::with_confirmed_key_focus(
            0,
            Some(42),
            |target| {
                events.borrow_mut().push(("focus", target));
                Ok(())
            },
            |target| {
                events.borrow_mut().push(("verify", target));
                false
            },
            || {
                events.borrow_mut().push(("dispatch", 0));
                Ok(())
            },
        );
        let failure = delivery_failed(result.unwrap_err());
        let fields = failure.fields();
        assert_eq!(fields["code"], "target_focus_unconfirmed");
        assert_eq!(fields["effect"], "refused");
        let events = events.borrow();
        assert!(events.len() >= 4);
        for pair in events.chunks(2) {
            assert_eq!(pair, &[("focus", 42), ("verify", 42)]);
        }
    }

    #[test]
    fn targeted_key_retries_focus_before_dispatch() {
        use std::cell::RefCell;
        let events = RefCell::new(Vec::new());
        let mut checks = 0;
        crate::input::ax_actions::with_confirmed_key_focus(
            0,
            Some(42),
            |target| {
                events.borrow_mut().push(("focus", target));
                Ok(())
            },
            |target| {
                events.borrow_mut().push(("verify", target));
                checks += 1;
                checks == 2
            },
            || {
                events.borrow_mut().push(("dispatch", 0));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            *events.borrow(),
            vec![
                ("focus", 42),
                ("verify", 42),
                ("focus", 42),
                ("verify", 42),
                ("dispatch", 0)
            ]
        );
    }

    #[test]
    fn confirmed_target_dispatches_once_and_window_keys_do_not_focus() {
        use std::cell::Cell;
        let sent = Cell::new(0);
        for target in [Some(42), None] {
            crate::input::ax_actions::with_confirmed_key_focus(
                0,
                target,
                |_| Ok(()),
                |_| true,
                || {
                    sent.set(sent.get() + 1);
                    Ok(())
                },
            )
            .unwrap();
        }
        assert_eq!(sent.get(), 2);
        let failed = crate::input::ax_actions::with_confirmed_key_focus(
            0,
            Some(42),
            |_| anyhow::bail!("focus unavailable"),
            |_| panic!("must not confirm failed focus"),
            || -> anyhow::Result<()> { panic!("must not dispatch") },
        );
        assert_eq!(failed.unwrap_err().to_string(), "focus unavailable");
        crate::input::ax_actions::with_confirmed_key_focus(
            0,
            None,
            |_| panic!("window key has no element"),
            |_| panic!("window key has no element"),
            || Ok(()),
        )
        .unwrap();
    }

    #[test]
    fn only_a_background_key_to_a_chromium_app_recommends_foreground() {
        use cua_driver_contract::{ActionDeliveryMode, ActionEffect, ActionEscalationTarget};
        let public = |confirmed, mode, chromium| {
            let sent = pressed(confirmed, mode, chromium);
            sent.record.public_result().unwrap()
        };
        let sent = public(false, DeliveryMode::BackgroundPreferred, false);
        assert_eq!(sent.effect, ActionEffect::Unverifiable);
        assert_eq!(sent.delivery.unwrap().mode, ActionDeliveryMode::Background);
        assert!(sent.escalation.is_none());

        let confirmed = public(true, DeliveryMode::BackgroundPreferred, false);
        assert_eq!(confirmed.effect, ActionEffect::Confirmed);
        assert_eq!(confirmed.evidence.unwrap().len(), 1);
        assert!(confirmed.escalation.is_none());

        let chromium = public(false, DeliveryMode::BackgroundPreferred, true);
        assert_eq!(chromium.effect, ActionEffect::Unverifiable);
        assert_eq!(
            chromium.escalation.unwrap().target,
            ActionEscalationTarget::Foreground
        );
        let foreground = public(false, DeliveryMode::Foreground, false);
        assert_eq!(
            foreground.delivery.unwrap().mode,
            ActionDeliveryMode::Foreground
        );
    }

    #[test]
    fn definitely_dead_pid_is_a_typed_delivery_failure() {
        let child = std::process::Command::new("/usr/bin/true")
            .spawn()
            .expect("spawn short-lived child");
        let pid = child.id() as i32;
        let mut child = child;
        child.wait().expect("wait for child exit");
        let failure = delivery_failed(validate_post_target(pid).unwrap_err());
        assert_eq!(failure.fields()["code"], "delivery_failed");
    }

    #[test]
    fn keys_that_open_a_popup_menu_are_checked_only_in_the_background() {
        for key in ["down", "up", "space", " ", "return", "enter", "ArrowDown"] {
            assert!(
                key_may_open_background_popup(false, false, key, &[]),
                "{key}"
            );
            // Foreground stays the caller's explicit choice.
            assert!(
                !key_may_open_background_popup(true, false, key, &[]),
                "{key}"
            );
            // The pixel form's focus click is gated on its own.
            assert!(
                !key_may_open_background_popup(false, true, key, &[]),
                "{key}"
            );
        }
        // Letters type-select an item without opening the menu.
        for key in ["o", "f", "1", "tab", "escape", "left"] {
            assert!(
                !key_may_open_background_popup(false, false, key, &[]),
                "{key}"
            );
        }
        assert!(!key_may_open_background_popup(
            false,
            false,
            "down",
            &["cmd"]
        ));
    }

    #[test]
    fn background_menu_equivalent_gate_requires_background_unlocked_window_target() {
        assert!(should_route_background_menu_equivalent(
            false,
            false,
            Some(42)
        ));
        assert!(!should_route_background_menu_equivalent(
            true,
            false,
            Some(42)
        ));
        assert!(!should_route_background_menu_equivalent(
            false,
            true,
            Some(42)
        ));
        assert!(!should_route_background_menu_equivalent(false, false, None));
    }

    #[test]
    fn foreground_hid_press_key_fails_fast_with_window_not_found_on_dead_window() {
        let start = std::time::Instant::now();
        let target = ForegroundTarget::hid(std::process::id() as libc::pid_t, 0);
        let err = target
            .run(|| -> anyhow::Result<()> { panic!("must not dispatch a key to a closed window") })
            .unwrap_err();
        assert!(
            start.elapsed() < std::time::Duration::from_millis(200),
            "dead window must fail fast without waiting for focus settle"
        );
        let failure = delivery_failed(err);
        let structured = failure.fields();
        assert_eq!(structured["code"], "window_not_found");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["dispatched"], false);
        assert_eq!(structured["window_id"], 0);
        let mismatch = delivery_failed(
            crate::input::skylight::check_window_owner_from(
                42,
                122,
                crate::windows::WindowOwner::ForeignPid {
                    owner_pid: 99,
                    owner_app_name: "Browser".into(),
                },
            )
            .unwrap_err()
            .into(),
        );
        let mismatch_structured = mismatch.fields();
        assert_eq!(mismatch_structured["code"], "window_pid_mismatch");
        assert_eq!(mismatch_structured["owner_pid"], 99);
        assert_eq!(mismatch_structured["window_id"], 122);
    }

    #[test]
    fn one_window_capture_serves_the_popup_checks_until_it_is_cleared() {
        let make_desc = |window_id, pid| crate::windows::WindowDescription {
            window_id,
            pid,
            app_name: "App".into(),
            title: "Win".into(),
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
        let mut cache = crate::windows::OnScreenWindows::default();
        let mut captures = 0usize;
        let first = cache.get_or_capture_with(|| {
            captures += 1;
            vec![make_desc(1, 10), make_desc(2, 42)]
        });
        assert!(stacked(first).covered(42, 2));
        let reused = cache.as_deref().expect("cached");
        assert!(!stacked(reused).raised(42, 10));
        assert_eq!(captures, 1);

        // Clearing across a mutating boundary or gate retry forces a fresh read.
        cache.clear();
        assert!(cache.as_deref().is_none());
        let refreshed = cache.get_or_capture_with(|| {
            captures += 1;
            vec![make_desc(2, 42), make_desc(1, 10)]
        });
        assert!(stacked(refreshed).raised(42, 10));
        assert_eq!(captures, 2);
    }

    #[test]
    fn ax_oracle_checks_web_area_once_for_definitive_and_rechecks_incomplete() {
        use std::cell::Cell;

        // Native control: polled 5 times before value changes; classification runs once.
        let web_checks = Cell::new(0);
        let state_reads = Cell::new(0);
        let dispatched = Cell::new(false);
        let changed = dispatch_with_ax_oracle_with(
            || Some(99usize),
            |&el| {
                assert_eq!(el, 99);
                web_checks.set(web_checks.get() + 1);
                WebAreaClassification::NonWebContent
            },
            |_| {
                let n = state_reads.get();
                state_reads.set(n + 1);
                Some(AxKeyState {
                    value: Some(if n >= 5 { "after" } else { "before" }.into()),
                    selected: None,
                })
            },
            || {
                dispatched.set(true);
                Ok(())
            },
            |check| (0..10).any(|_| check()),
        )
        .expect("dispatch ok");
        assert!(dispatched.get());
        assert!(changed);
        assert_eq!(
            web_checks.get(),
            1,
            "definitive NonWebContent must be hoisted across poll ticks"
        );
        assert_eq!(state_reads.get(), 6, "1 initial read + 5 poll ticks");

        // Native control that never changes: classification still runs once across 12 ticks.
        let web_checks = Cell::new(0);
        let state_reads = Cell::new(0);
        let changed = dispatch_with_ax_oracle_with(
            || Some(7usize),
            |_| {
                web_checks.set(web_checks.get() + 1);
                WebAreaClassification::NonWebContent
            },
            |_| {
                state_reads.set(state_reads.get() + 1);
                Some(AxKeyState {
                    value: None,
                    selected: Some(false),
                })
            },
            || Ok(()),
            |check| {
                for _ in 0..12 {
                    if check() {
                        return true;
                    }
                }
                false
            },
        )
        .expect("dispatch ok");
        assert!(!changed);
        assert_eq!(web_checks.get(), 1);
        assert_eq!(state_reads.get(), 13);

        // Web area element: skips both `read_state` and `poll`, still dispatches.
        let web_checks = Cell::new(0);
        let changed = dispatch_with_ax_oracle_with(
            || Some(11usize),
            |_| {
                web_checks.set(web_checks.get() + 1);
                WebAreaClassification::WebContent
            },
            |_| panic!("must not read AX state for web area element"),
            || Ok(()),
            |_| panic!("must not poll AX state for web area element"),
        )
        .expect("dispatch ok");
        assert!(!changed);
        assert_eq!(web_checks.get(), 1);

        // Incomplete classification before dispatch is re-checked on poll ticks;
        // once a tick resolves to WebContent, it suppresses readback and is cached.
        let web_checks = Cell::new(0);
        let state_reads = Cell::new(0);
        let changed = dispatch_with_ax_oracle_with(
            || Some(12usize),
            |_| {
                let n = web_checks.get();
                web_checks.set(n + 1);
                if n < 2 {
                    WebAreaClassification::Incomplete
                } else {
                    WebAreaClassification::WebContent
                }
            },
            |_| {
                let n = state_reads.get();
                state_reads.set(n + 1);
                Some(AxKeyState {
                    value: Some(if n >= 2 { "shim-echo" } else { "before" }.into()),
                    selected: None,
                })
            },
            || Ok(()),
            |check| (0..6).any(|_| check()),
        )
        .expect("dispatch ok");
        assert!(!changed, "late WebContent must suppress untrusted readback");
        assert_eq!(web_checks.get(), 3, "before + tick 0 + tick 1 (cached)");
        assert_eq!(state_reads.get(), 2, "before + tick 0 only");

        // Incomplete -> NonWebContent caches NonWebContent for subsequent ticks.
        let web_checks = Cell::new(0);
        let state_reads = Cell::new(0);
        let changed = dispatch_with_ax_oracle_with(
            || Some(13usize),
            |_| {
                let n = web_checks.get();
                web_checks.set(n + 1);
                if n == 0 {
                    WebAreaClassification::Incomplete
                } else {
                    WebAreaClassification::NonWebContent
                }
            },
            |_| {
                let n = state_reads.get();
                state_reads.set(n + 1);
                Some(AxKeyState {
                    value: Some(if n >= 4 { "after" } else { "before" }.into()),
                    selected: None,
                })
            },
            || Ok(()),
            |check| (0..8).any(|_| check()),
        )
        .expect("dispatch ok");
        assert!(changed);
        assert_eq!(web_checks.get(), 2, "before (Incomplete) + tick 0 (cached)");

        // No focused element: skips web-area check, read_state, and poll.
        let changed = dispatch_with_ax_oracle_with::<usize>(
            || None,
            |_| panic!("must not check web area when no element is focused"),
            |_| panic!("must not read AX state when no element is focused"),
            || Ok(()),
            |_| panic!("must not poll when no element is focused"),
        )
        .expect("dispatch ok");
        assert!(!changed);
    }

    #[test]
    fn press_key_timings_threshold_and_serialization() {
        let fast = PressKeyTimings {
            popup_check: 1,
            menu_equiv: 2,
            gate: 3,
            toolkit_detect: 4,
            key_scope_enter: 5,
            watch_snap: 7,
            deliver: 8,
            watch_detect: 9,
            chromium_check: 10,
            key_scope_drop: 11,
            total: SLOW_PRESS_KEY_LOG_MS,
        };
        assert!(!should_log_slow_press_key_timings(&fast));
        let rendered = serde_json::to_value(fast).expect("serialize press_key timings");
        assert_eq!(rendered["popup_check"], 1);
        assert_eq!(rendered["menu_equiv"], 2);
        assert_eq!(rendered["gate"], 3);
        assert_eq!(rendered["toolkit_detect"], 4);
        assert_eq!(rendered["key_scope_enter"], 5);
        assert_eq!(rendered["watch_snap"], 7);
        assert_eq!(rendered["deliver"], 8);
        assert_eq!(rendered["watch_detect"], 9);
        assert_eq!(rendered["chromium_check"], 10);
        assert_eq!(rendered["key_scope_drop"], 11);
        assert_eq!(rendered["total"], SLOW_PRESS_KEY_LOG_MS);

        let slow = PressKeyTimings {
            total: SLOW_PRESS_KEY_LOG_MS + 1,
            ..PressKeyTimings::default()
        };
        assert!(should_log_slow_press_key_timings(&slow));
    }
}

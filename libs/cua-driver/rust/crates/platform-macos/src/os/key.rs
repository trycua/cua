// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Press one key, with modifiers. In the background a menu shortcut goes through its menu item, and
//! any other key to the process while the window is its key window.

use super::{
    cursor::{position_desktop_keyboard_cursor, position_keyboard_cursor_with_bounds},
    foreground::{Front, Guard},
    gate::Asked,
    guarded::{run_guarded_with_snapshot, run_input},
    key_scope::{
        acquire_key_scope, locked_keys_may_send, locked_pixel_refusal, window_keyboard_action,
        KeyScopeHints, LOCKED_KEYS_STOPPED,
    },
    menu::{
        equivalent::{self, Combo, Equivalent, Ran, Subject},
        raise,
    },
    native::{event_transport, Native},
    pixel_focus::focus_by_pixel,
    popup::{is_page_drawn_dropdown, popup_menu_is_open},
    refuse::needs_window,
    text::{
        classify_target_web_area, is_browser_pid, is_chromium_embedder, web_readback_is_untrusted,
        window_focus_is_browser_chrome_field, WebAreaClassification,
    },
    timing::Steps,
};
use crate::{
    apps,
    ax::{
        bindings::{copy_bool_attr, copy_string_attr, AXUIElementRef, Ax},
        exact_target::{addressed_or_focused, probe_focused_element_in_window},
        snapshot::RetainedElement,
    },
    events::{active_focused_element_observer_state, AxSignal, AxWait},
    input::{
        ax_actions,
        keyboard::{
            is_screen_sharing_pid, opens_popup_menu, press_key, press_key_bare_global,
            press_key_direct, press_key_global, press_key_while, KeyForwarder,
        },
        skylight::{self, ForegroundTarget, WindowKeyScope},
    },
    key_focus_guard::menu_would_raise,
    window_change_detector::WindowChangeDetector,
    windows::{
        ActionWindowSnapshot, FocusedElementStamp, InvalidateWindowCacheGuard, OnScreenWindows,
        PanelRoute,
    },
};
use cua_driver_core::os::Sent;
use cua_driver_core::{
    action_record::{ActionTransport, EscalationKind, EvidenceKind},
    background_input::BackgroundAction,
    command::DeliveryMode,
    desktop_state::{desktop, spawn_blocking},
    os::{notes, Aimed, Attempt, DeliveryOutcome, FocusClick, Input, Key, Refusal},
};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Eq, PartialEq)]
struct AxKeyState {
    value: Option<String>,
    selected: Option<bool>,
}

fn validate_post_target(pid: i32) -> anyhow::Result<()> {
    // Posting is a void call that proves nothing, but a process that is gone can be refused before.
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
    // The element does not change, so a definitive answer holds; an incomplete read is repeated.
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
    // Native controls publish their new value on the next turn. The exact element is read, so that
    // a focus move confirms nothing.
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

type FocusedElementProbe = (Option<Ax>, Option<u32>);

/// Refusal for a key that would open a closed popup's menu in a covered window. A web menu button
/// raises nothing.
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
            raise::popup_refusal((pid, window_id), &format!("{doing} on {target}"), &current)
        })
    });
    (refusal, observed)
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
    steps: Steps,
    _cache_guard: InvalidateWindowCacheGuard,
}

type Act = Aimed<Native, Key, KeyAim>;

impl Native {
    pub(super) async fn send_key(&self, input: Input<Self, Key>) -> Sent {
        if input.desktop {
            return self.key_screen(input).await;
        }
        let mut act = Aimed::prepare(self, input, Self::key_aim, Self::key_show).await?;
        if act.input.point.is_some() && !self.key_focus_at(&mut act).await? {
            act.focus(self).await?;
        }
        if let Attempt::Done(sent) = self.control_key(&mut act).await? {
            return Ok(sent);
        }
        act.deliver(self, Self::key_front, Self::bg_key, Self::fg_key)
            .await
    }

    async fn key_screen(&self, input: Input<Self, Key>) -> Result<DeliveryOutcome, Refusal> {
        let _cache_guard = InvalidateWindowCacheGuard::new();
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
        let _cache_guard =
            if !input.desktop && input.point.is_none() && !foreground && !input.action.locked {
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
            steps: started_steps(input),
            _cache_guard,
        };
        aim.refuse_covered_popup(input).await?;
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

    async fn key_focus_at(&self, Aimed { input, aim }: &mut Act) -> Result<bool, Refusal> {
        // The menu route focuses the point after it made the window key.
        if aim.menu.is_none() {
            aim.focus_point(self, input).await?;
        }
        Ok(true)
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
        let (pid, prompt) = (input.pid as i32, input.call.prompt);
        let element = aim.element.as_ref().map(RetainedElement::as_ptr);
        let modifiers: Vec<&str> = aim.modifiers.iter().map(String::as_str).collect();
        let confirmed = dispatch_with_ax_oracle(pid, aim.window, element, None, || {
            front.send(|| {
                with_key_focus(pid, element, || {
                    press_key_bare_global(prompt, pid, &aim.key, &modifiers)
                })
            })
        });
        let confirmed = confirmed.map_err(lost)?;
        Ok(pressed(confirmed, input.call.delivery, false))
    }
}

/// Send once the element, if there is one, holds the keyboard focus.
fn with_key_focus(
    pid: i32,
    element: Option<usize>,
    send: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    ax_actions::with_confirmed_key_focus(
        pid,
        element,
        ax_actions::focus_element,
        |target| ax_actions::element_has_keyboard_focus(pid, target),
        send,
    )
}

impl KeyAim {
    /// An arrow, Space or Return opens a closed popup's menu, which raises a covered window.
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
        self.steps.add("popup_check_ms", started);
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
        let asked = Asked {
            pid,
            window_id: wid,
            action: window_keyboard_action(BackgroundAction::GenericKey),
            locked_input: input.action.locked,
            allow_cached_window: !foreground && input.point.is_none() && !input.action.locked,
        };
        let element = self.element.as_ref().map(RetainedElement::as_ptr);
        self.under_lock = asked
            .admit_from(&mut self.snapshot, element, None, &mut self.steps)
            .await?;
        if self.scope.is_none() && !self.under_lock {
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
            let prior_front = snapshot.prior_front();
            let watch =
                WindowChangeDetector::snapshot_with_windows(prior_front, snapshot.on_screen_mut());
            (snapshot, prior_front, watch)
        });
        let watched = watched.await;
        self.steps.add("watch_snap_ms", started);
        let (snapshot, prior_front, watch) = watched.map_err(Refusal::task)?;
        let on_screen = snapshot.on_screen().clone();
        let reuse = !foreground && input.point.is_none() && !under_lock && self.element.is_none();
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
            dispatch_with_ax_oracle(pid, window, element, seen_element, || {
                with_key_focus(pid, element, || {
                    let Some(wid) = window.filter(|_| !foreground && !locked) else {
                        return press_key(pid, &key, &modifiers);
                    };
                    match PanelRoute::find_with_focused(pid, window, true, seen_window) {
                        Some(route) => press_in_panel(&route, (pid, wid), &key, &modifiers),
                        None => press_key_direct(pid, &key, &modifiers),
                    }
                })
            })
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

    /// The web check runs once when it is definite, and again on each tick
    /// while it is not: a page's echo is no evidence.
    #[test]
    fn the_oracle_trusts_only_a_native_value_that_changed() {
        use WebAreaClassification::{Incomplete, NonWebContent, WebContent};
        // Classifications by check, and the read at which the value changes.
        let run = |areas: &[WebAreaClassification], changes_at: usize| {
            let (checks, reads) = (Cell::new(0), Cell::new(0));
            let changed = dispatch_with_ax_oracle_with(
                || Some(7usize),
                |_| {
                    let area = areas[checks.get().min(areas.len() - 1)];
                    checks.set(checks.get() + 1);
                    area
                },
                |_| {
                    reads.set(reads.get() + 1);
                    let value = if reads.get() > changes_at {
                        "after"
                    } else {
                        "before"
                    };
                    Some(AxKeyState {
                        value: Some(value.into()),
                        selected: None,
                    })
                },
                || Ok(()),
                |check| (0..10).any(|_| check()),
            );
            (changed.unwrap(), checks.get(), reads.get())
        };
        assert_eq!(run(&[NonWebContent], 5), (true, 1, 6));
        assert_eq!(run(&[NonWebContent], 99), (false, 1, 11));
        assert_eq!(run(&[WebContent], 1), (false, 1, 0));
        assert_eq!(run(&[Incomplete, Incomplete, WebContent], 2), (false, 3, 2));
        assert_eq!(run(&[Incomplete, NonWebContent], 4), (true, 2, 5));
        // Nothing focused: the key goes out, and nothing is read.
        let unfocused = dispatch_with_ax_oracle_with::<usize>(
            || None,
            |_| panic!("not read"),
            |_| panic!("not read"),
            || Ok(()),
            |_| panic!("not read"),
        );
        assert!(!unfocused.unwrap());
    }
}
